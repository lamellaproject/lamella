//! Inference of a generic method's type arguments -- ECMA-334 4th ed **25.6.4**.

use crate::bound::Binder;
use crate::conversion::ReferenceConversions;
use crate::symbols::{MethodSymbol, Variance, definition_symbol, substitute};
use crate::special::SpecialType;
use crate::types::{TypeParameterSymbol, TypeSymbol};
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::version::LanguageVersion;
#[cfg(test)]
use alloc::borrow::ToOwned;

/// The type arguments inferred for `method` from `arguments`, in the method's declaration order --
/// or `None` when 25.6.4 fails for it, which is not itself an error (the method simply does not
/// participate in overload resolution).
///
/// `arguments` are the ARGUMENT types in call order, as [`argument_type`](crate::bound) produces
/// them -- so a `ref x` argument arrives as [`TypeSymbol::ByRef`], matching the parameter's own
/// spelling.
///
/// **A non-generic method is not this function's business** and yields `None`; the caller keeps it
/// as a candidate for the ordinary reason.
#[must_use]
pub(crate) fn infer_method_type_arguments(
    binder: &Binder,
    method: &MethodSymbol,
    arguments: &[TypeSymbol],
) -> Option<Vec<TypeSymbol>> {
    if method.type_parameters.is_empty() {
        return None;
    }
    if !method.accepts_normal_count(arguments.len()) {
        return None;
    }
    if has_input_parameters(method) {
        return infer_input_bounds(binder, method, arguments, None, false);
    }
    let mut pool = Pool::new(&method.type_parameters);
    for (argument, parameter) in arguments.iter().zip(&method.parameters) {
        if !relate_argument(binder, argument, parameter, &mut pool) {
            return None;
        }
    }
    pool.complete()
}

/// Infers from the element type of a parameter array. The caller tries
/// this form when inference fails in normal form or the inferred method
/// does not apply (ECMA-334 4th ed 25.6.4, Inference of type arguments).
#[must_use]
pub(crate) fn infer_expanded_type_arguments(
    binder: &Binder,
    method: &MethodSymbol,
    arguments: &[TypeSymbol],
) -> Option<Vec<TypeSymbol>> {
    if method.type_parameters.is_empty() || !method.accepts_expanded_count(arguments.len()) {
        return None;
    }
    if has_input_parameters(method) {
        return infer_input_bounds(binder, method, arguments, None, true);
    }
    let fixed = method.parameters.len().checked_sub(1)?;
    let TypeSymbol::Array { element, rank: 1 } = &method.parameters[fixed] else {
        return None;
    };
    let mut pool = Pool::new(&method.type_parameters);
    for (index, argument) in arguments.iter().enumerate() {
        let parameter = if index < fixed {
            &method.parameters[index]
        } else {
            &**element
        };
        if !relate_argument(binder, argument, parameter, &mut pool) {
            return None;
        }
    }
    pool.complete()
}

/// The pooled inferences: at most one type per method type parameter, because 25.6.4 requires the
/// set to be CONSISTENT and a second, different inference for the same parameter is exactly the
/// inconsistency. Recording the conflict as a failure at the moment it appears is the same verdict
/// the clause reaches after pooling, and it keeps the failing parameter identifiable.
struct Pool<'a> {
    parameters: &'a [TypeParameterSymbol],
    inferred: Vec<Option<TypeSymbol>>,
    omitted_input: bool,
}

impl<'a> Pool<'a> {
    fn new(parameters: &'a [TypeParameterSymbol]) -> Self {
        Self { parameters, inferred: alloc::vec![None; parameters.len()], omitted_input: false }
    }

    fn record(&mut self, parameter: &TypeParameterSymbol, ty: &TypeSymbol) -> bool {
        let Some(index) = self.parameters.iter().position(|declared| declared == parameter) else {
            return false;
        };
        match &mut self.inferred[index] {
            Some(existing) if *existing == *ty => {
                *existing = existing.merge_tuple_names(ty);
                true
            }
            Some(_) => false,
            none => {
                *none = Some(ty.clone());
                true
            }
        }
    }

    /// The pool as a full argument list, or `None` when it is INCOMPLETE -- some type parameter
    /// received no inference at all. `T Make<T>()` is the pure case: nothing in the argument list
    /// mentions `T`, every argument relates successfully, and the method is still uninferable.
    fn complete(self) -> Option<Vec<TypeSymbol>> {
        self.inferred.into_iter().collect()
    }
}

/// A type parameter argument converts to its effective base class and interfaces
/// (ECMA-334 4th ed 13.1.4, Implicit reference conversions, and 13.1.5, Boxing conversions).
fn relate_argument(
    binder: &Binder,
    argument: &TypeSymbol,
    parameter: &TypeSymbol,
    pool: &mut Pool<'_>,
) -> bool {
    if pool.omitted_input && let TypeSymbol::ByRef(element) = parameter {
        return relate_argument(binder, argument, element, pool);
    }
    if matches!(argument, TypeSymbol::Parameter(_))
        && matches!(parameter, TypeSymbol::Instantiation { .. })
        && involves(parameter, pool.parameters)
    {
        return relate_constructed(
            binder, argument, parameter, pool, Variance::Covariant, Some(binder),
        );
    }
    relate(binder, argument, parameter, pool, Variance::Covariant)
}

pub(crate) fn has_input_parameters(method: &MethodSymbol) -> bool {
    method.signature_parameter_modes().any(|mode| mode == crate::symbols::ParameterMode::In)
}

/// Collect bounds from every argument before choosing a type. A written
/// input fixes the direction to exact. Without the modifier the expression
/// supplies a lower bound on the element type (ECMA-334 7th ed 12.6.3.2,
/// The first phase).
pub(crate) fn infer_input_bounds(
    binder: &Binder,
    method: &MethodSymbol,
    arguments: &[TypeSymbol],
    filled: Option<&[Option<usize>]>,
    expanded: bool,
) -> Option<Vec<TypeSymbol>> {
    let last = method.parameters.len().checked_sub(1)?;
    let slots = filled.map_or(arguments.len(), <[_]>::len);
    if !expanded && slots > method.parameters.len() {
        return None;
    }
    let variables = &method.type_parameters;
    let mut pool = (binder.language_version() == LanguageVersion::CSharp2).then(|| Pool::new(variables));
    let mut bounds = InputBounds { variables, sets: alloc::vec![Vec::new(); variables.len()] };
    let mut array_argument = None;
    for slot in 0..slots {
        let index = match filled {
            Some(mapping) => match mapping[slot] {
                Some(index) => index,
                None => continue,
            },
            None => slot,
        };
        let argument = &arguments[index];
        let parameter = if expanded && slot >= last {
            let TypeSymbol::Array { element, rank: 1 } = &method.parameters[last] else {
                return None;
            };
            element.as_ref()
        } else {
            if method.is_params && slot == last {
                array_argument = Some(argument);
            }
            &method.parameters[slot]
        };
        let omitted = method.parameter_mode(slot) == Some(crate::symbols::ParameterMode::In)
            && !matches!(argument, TypeSymbol::ByRef(_));
        if let Some(pool) = &mut pool {
            pool.omitted_input = omitted;
            if !relate_argument(binder, argument, parameter, pool) {
                return None;
            }
            continue;
        }
        let actual = match argument {
            TypeSymbol::ByRef(element) => element.as_ref(),
            _ => argument,
        };
        let (target, direction) = match parameter {
            TypeSymbol::ByRef(element) if omitted => (element.as_ref(), Variance::Covariant),
            TypeSymbol::ByRef(element) => (element.as_ref(), Variance::Invariant),
            _ => (parameter, Variance::Covariant),
        };
        collect_input_bounds(binder, actual, target, direction, &mut bounds);
    }
    let inferred = match pool {
        Some(pool) => pool.complete()?,
        None => bounds.sets.iter().map(|set| fix_input_bounds(binder, set)).collect::<Option<Vec<_>>>()?,
    };
    // A scalar can contribute a new bound in the expanded form even
    // when the fixed arguments suffice to infer the normal signature
    // (ECMA-334 4th ed 25.6.4, Inference of type arguments).
    if let Some(argument) = array_argument
        && !crate::bound::has_no_type_of_its_own(argument)
        && !binder.converts(argument, &substitute(&method.parameters[last], variables, &inferred))
        && let Some(expanded) = infer_input_bounds(binder, method, arguments, filled, true)
    {
        return Some(expanded);
    }
    Some(inferred)
}

struct InputBounds<'a> {
    variables: &'a [TypeParameterSymbol],
    sets: Vec<Vec<(Variance, TypeSymbol)>>,
}

/// For reference type arguments, covariance preserves the direction of
/// a bound and contravariance reverses it. Invariant positions require
/// exact inference (C# 4.0 spec, 7.5.2.9, Lower-bound inferences, and
/// 7.5.2.10, Upper-bound inferences).
fn collect_input_bounds(
    binder: &Binder,
    actual: &TypeSymbol,
    target: &TypeSymbol,
    direction: Variance,
    bounds: &mut InputBounds<'_>,
) {
    use Variance::{Contravariant, Covariant, Invariant};
    if !involves(target, bounds.variables) {
        return;
    }
    if let Some(elements) = crate::bound::tuple_expression_elements(actual) {
        if let Some(parameters) = crate::bound::tuple_parameter_elements(target, elements.len(), binder.language_version()) {
            for (element, parameter) in elements.iter().zip(parameters) {
                collect_input_bounds(binder, element, parameter, direction, bounds);
            }
        } else if let Some(own) = crate::bound::tuple_expression_type(actual) {
            collect_input_bounds(binder, &own, target, direction, bounds);
        }
        return;
    }
    if actual.is_error() || matches!(actual, TypeSymbol::Special(SpecialType::Null))
        || crate::bound::has_no_type_of_its_own(actual)
    {
        return;
    }
    if let TypeSymbol::Parameter(variable) = target {
        if let Some(index) = bounds.variables.iter().position(|v| v == variable.as_ref()) {
            let set = &mut bounds.sets[index];
            if !set.iter().any(|(kind, ty)| *kind == direction && ty == actual) {
                set.push((direction, actual.clone()));
            }
        }
        return;
    }
    if let (TypeSymbol::Pointer(a), TypeSymbol::Pointer(p)) = (actual, target) {
        collect_input_bounds(binder, a, p, Invariant, bounds);
        return;
    }
    let elements = match (actual, target) {
        (TypeSymbol::Array { element: a, rank: r }, TypeSymbol::Array { element: p, rank: s })
            if r == s => Some((a.as_ref(), p.as_ref())),
        (TypeSymbol::Array { element, rank: 1 }, _) if direction == Covariant =>
            input_array_interface(binder, target).map(|p| (element.as_ref(), p)),
        (_, TypeSymbol::Array { element, rank: 1 }) if direction == Contravariant =>
            input_array_interface(binder, actual).map(|a| (a, element.as_ref())),
        _ => None,
    };
    if let Some((a, p)) = elements {
        let next = if binder.satisfies_reference_type_constraint(a) { direction } else { Invariant };
        collect_input_bounds(binder, a, p, next, bounds);
        return;
    }
    // Two nullable types contribute their underlying types directly
    // (ECMA-334 5th ed 12.6.3.10, Lower-bound inferences).
    if direction == Covariant && binder.language_version() >= LanguageVersion::CSharp5
        && let Some(a) = crate::conversion::nullable_underlying(actual)
        && let Some(p) = crate::conversion::nullable_underlying(target)
    {
        collect_input_bounds(binder, a, p, direction, bounds);
        return;
    }
    let (pattern, source) = if direction == Contravariant { (actual, target) } else { (target, actual) };
    let TypeSymbol::Instantiation { definition, arguments } = pattern else { return };
    let Some(found) = unique_input_construction(binder, source, pattern, direction == Invariant) else {
        return;
    };
    let generic = definition_symbol(definition, arguments.len());
    let info = binder.model().get_by_symbol(&generic);
    for (index, (u, v)) in found.iter().zip(arguments).enumerate() {
        let (a, p) = if direction == Contravariant { (v, u) } else { (u, v) };
        let next = if binder.language_version() >= LanguageVersion::CSharp4
            && binder.satisfies_reference_type_constraint(a)
        {
            match (direction, info.as_ref().and_then(|i| i.type_parameter_variance.get(index))) {
                (_, Some(Covariant)) => direction,
                (Covariant, Some(Contravariant)) => Contravariant,
                (Contravariant, Some(Contravariant)) => Covariant,
                _ => Invariant,
            }
        } else {
            Invariant
        };
        collect_input_bounds(binder, a, p, next, bounds);
    }
}

fn input_array_interface<'a>(binder: &Binder, ty: &'a TypeSymbol) -> Option<&'a TypeSymbol> {
    let TypeSymbol::Instantiation { arguments, .. } = ty else { return None };
    let [element] = &arguments[..] else { return None };
    let array = element.clone().into_array(1);
    ReferenceConversions::in_scope(binder).implicit(&array, ty).then_some(element)
}

/// The same construction can be inherited along several paths. Two distinct
/// constructions give no inference for this argument (C# 3.0 spec,
/// 7.4.2.9, Lower-bound inferences).
fn unique_input_construction(
    binder: &Binder,
    source: &TypeSymbol,
    pattern: &TypeSymbol,
    exact: bool,
) -> Option<crate::types::TypeArguments> {
    let mut found = None;
    let mut pending = alloc::vec![(source.clone(), Vec::new())];
    let mut seen = Vec::new();
    while let Some((current, mut path)) = pending.pop() {
        if seen.contains(&current)
            || path.iter().any(|base| crate::symbols::same_type_definition(base, &current))
        {
            continue;
        }
        if crate::symbols::same_type_definition(pattern, &current)
            && let TypeSymbol::Instantiation { arguments, .. } = &current
        {
            if found.is_some() {
                return None;
            }
            found = Some(arguments.clone());
            seen.push(current);
            continue;
        }
        if exact {
            return None;
        }
        let bases = match binder.constraints_of_type_parameter(&current) {
            Some(constraints) => constraints.types.to_vec(),
            None => binder.model().listed_bases(&current),
        };
        path.push(current.clone());
        seen.push(current);
        pending.extend(bases.into_iter().map(|ty| (ty, path.clone())));
    }
    found
}

/// Test every candidate against every bound first. Only the survivors
/// participate in the final comparison (C# 3.0 spec, 7.4.2.10, Fixing).
fn fix_input_bounds(binder: &Binder, set: &[(Variance, TypeSymbol)]) -> Option<TypeSymbol> {
    let version = binder.language_version();
    let converts = |from: &TypeSymbol, to: &TypeSymbol| {
        from == to || if version == LanguageVersion::CSharp3 {
            binder.builtin_implicit_conversion(from, to)
        } else {
            binder.converts(from, to)
        }
    };
    let mut choices = Vec::new();
    for (_, candidate) in set {
        if !choices.contains(&candidate) && set.iter().all(|(direction, bound)| match direction {
            _ if version == LanguageVersion::CSharp3 => converts(bound, candidate),
            Variance::Invariant => bound == candidate,
            Variance::Covariant => converts(bound, candidate),
            Variance::Contravariant => converts(candidate, bound),
        }) {
            choices.push(candidate);
        }
    }
    // The direction changes between C# 4.0 spec, 7.5.2.11, Fixing,
    // and ECMA-334 5th ed 12.6.3.12, Fixing.
    let mut best = choices.iter().copied().filter(|candidate| choices.iter().all(|other| {
        if version < LanguageVersion::CSharp5 {
            converts(candidate, other)
        } else {
            converts(other, candidate)
        }
    }));
    let result = best.next()?;
    best.next().is_none().then(|| result.clone())
}

/// Relates one argument type `a` to one parameter type `p`, adding to `pool`. `false` means
/// *"type inference fails for the generic method"* -- distinct from relating successfully while
/// inferring nothing, which the clause is careful to call success.
fn relate(
    binder: &Binder,
    a: &TypeSymbol,
    p: &TypeSymbol,
    pool: &mut Pool<'_>,
    mut direction: Variance,
) -> bool {
    let (mut a, mut p) = (a, p);
    loop {
        if !involves(p, pool.parameters) {
            return true;
        }
        // An argument with NO TYPE OF ITS OWN -- a `default` literal, or a conditional or switch
        // expression whose arms have no type in common -- is passed over as `null` is: it takes
        // the type of the parameter it is passed to, so it has none to offer while that type is
        // being inferred.
        if let Some(elements) = crate::bound::tuple_expression_elements(a) {
            return relate_tuple_expression(binder, a, &elements, p, pool, direction);
        }
        if matches!(a, TypeSymbol::Special(SpecialType::Null))
            || a.is_error()
            || crate::bound::has_no_type_of_its_own(a)
        {
            return true;
        }
        match p {
            TypeSymbol::Array {
                element: parameter_element,
                rank: parameter_rank,
            } => match a {
                TypeSymbol::Array {
                    element: argument_element,
                    rank,
                } if rank == parameter_rank => {
                    if binder.language_version() >= LanguageVersion::CSharp3
                        && !binder.satisfies_reference_type_constraint(argument_element)
                    {
                        direction = Variance::Invariant;
                    }
                    a = argument_element;
                    p = parameter_element;
                }
                TypeSymbol::Instantiation {
                    definition,
                    arguments,
                } if *parameter_rank == 1
                    && arguments.len() == 1
                    && is_sequence_interface(definition) =>
                {
                    a = &arguments[0];
                    p = parameter_element;
                }
                _ => return false,
            },
            TypeSymbol::Parameter(parameter) => return pool.record(parameter, a),
            TypeSymbol::Instantiation { .. } => {
                return relate_constructed(binder, a, p, pool, direction, None);
            }
            TypeSymbol::ByRef(parameter_element) => match a {
                TypeSymbol::ByRef(argument_element) => {
                    direction = Variance::Invariant;
                    a = argument_element;
                    p = parameter_element;
                }
                _ => return false,
            },
            TypeSymbol::Pointer(parameter_element) => match a {
                TypeSymbol::Pointer(argument_element) => {
                    direction = Variance::Invariant;
                    a = argument_element;
                    p = parameter_element;
                }
                _ => return false,
            },
            TypeSymbol::Special(_) | TypeSymbol::Named(_) | TypeSymbol::Error => return true,
        }
    }
}

/// A tuple expression offers the types of its elements, one by one, to a tuple type of as many elements, and the type that they
/// give it to any other parameter. An element without a type offers nothing.
fn relate_tuple_expression(
    binder: &Binder,
    tuple: &TypeSymbol,
    elements: &[TypeSymbol],
    parameter: &TypeSymbol,
    pool: &mut Pool<'_>,
    direction: Variance,
) -> bool {
    if let Some(parameters) = crate::bound::tuple_parameter_elements(parameter, elements.len(), binder.language_version()) {
        return elements.iter().zip(parameters).all(|(element, parameter)| relate(binder, element, parameter, pool, direction));
    }
    crate::bound::tuple_expression_type(tuple).is_none_or(|own| relate(binder, &own, parameter, pool, direction))
}

/// The constructed-type bullet: *"for each method type parameter MX that occurs in P, exactly one
/// type TX can be determined such that replacing each MX with each TX produces a type to which A is
/// convertible by a standard implicit conversion."*
///
/// **THE CONVERTIBILITY IS WHY THIS SEARCHES A's BASES RATHER THAN COMPARING TWO TYPES.** For
/// `Unwrap<T>(Box<T> b)` called with an `IntBox : Box<int>`, no comparison of `IntBox` against
/// `Box<T>` finds anything; what makes `T` be `int` is that `Box<int>` is the one instantiation of
/// `Box` that `IntBox` converts to. A direct `Box<int>` argument is the same search finding itself.
///
/// *"If, for a given MX, no TX exists, or MORE THAN ONE TX exists, then type inference fails ... a
/// situation where more than one TX exists can only occur if P is a generic interface type and A
/// implements multiple constructed versions of that interface."* Hence the dedupe-then-count: two
/// PATHS to `IEnumerable<int>` are one TX; `IEnumerable<int>` beside `IEnumerable<string>` is two.
fn relate_constructed(
    binder: &Binder,
    a: &TypeSymbol,
    p: &TypeSymbol,
    pool: &mut Pool<'_>,
    direction: Variance,
    source_scope: Option<&Binder>,
) -> bool {
    let TypeSymbol::Instantiation {
        definition,
        arguments: parameter_arguments,
    } = p
    else {
        return false;
    };
    let model = binder.model();
    if let TypeSymbol::Array { element, rank: 1 } = a
        && let [parameter_element] = &parameter_arguments[..]
    {
        let interface = TypeSymbol::Instantiation {
            definition: definition.clone(),
            arguments: alloc::vec![element.as_ref().clone()].into(),
        };
        let conversions = ReferenceConversions::in_scope(binder);
        if direction != Variance::Covariant || !conversions.implicit(a, &interface) {
            return false;
        }
        // A vector supplies its element type for lower-bound inference (C# 3.0 spec,
        // 7.4.2.9, Lower-bound inferences). The conversion checks which interfaces its
        // core library supplies. ECMA-334 5th ed 12.6.3.10, Lower-bound inferences,
        // adds the two read-only interfaces.
        let iso2 = binder.language_version() == LanguageVersion::CSharp2;
        if !iso2 && !binder.satisfies_reference_type_constraint(element) {
            return infer_exact_array_element(element, parameter_element, pool);
        }
        return relate_argument(binder, element, parameter_element, pool)
            && (!iso2 || unique_array_interface(conversions, a, p, pool));
    }
    let mut found: Vec<Vec<TypeSymbol>> = Vec::new();
    let mut visited: Vec<TypeSymbol> = Vec::new();
    let mut pending: Vec<TypeSymbol> = alloc::vec![a.clone()];
    while let Some(current) = pending.pop() {
        if visited.contains(&current) {
            continue;
        }
        visited.push(current.clone());
        if let Some(bounds) = source_scope.and_then(|binder| binder.constraints_of_type_parameter(&current))
        {
            pending.extend(bounds.types.iter().cloned());
            continue;
        }
        if let TypeSymbol::Instantiation {
            definition: current_definition,
            arguments,
        } = &current
        {
            if current_definition == definition && arguments.len() == parameter_arguments.len() {
                let arguments = arguments.to_vec();
                if !found.contains(&arguments) {
                    found.push(arguments);
                }
            }
        }
        let Some(info) = model.get_by_symbol(&current) else {
            continue;
        };
        for base in &info.bases {
            pending.push(base.clone());
        }
        if let Some(base) = &info.base {
            pending.push(base.clone());
        }
    }
    let [arguments] = &found[..] else {
        return false;
    };
    // From C# 4, variance determines whether a nested array supplies a lower bound
    // (C# 4.0 spec, 7.5.2.9, Lower-bound inferences, and 7.5.2.10, Upper-bound inferences).
    let generic = definition_symbol(definition, arguments.len());
    let info = model.get_by_symbol(&generic);
    parameter_arguments
        .iter()
        .zip(arguments)
        .enumerate()
        .all(|(index, (parameter, argument))| {
            let nested = if binder.language_version() >= LanguageVersion::CSharp4
                && binder.satisfies_reference_type_constraint(argument)
            {
                let variance = info.as_ref().and_then(|ty| ty.type_parameter_variance.get(index));
                match (direction, variance) {
                    (direction, Some(Variance::Covariant)) => direction,
                    (Variance::Covariant, Some(Variance::Contravariant)) => Variance::Contravariant,
                    (Variance::Contravariant, Some(Variance::Contravariant)) => Variance::Covariant,
                    _ => Variance::Invariant,
                }
            } else {
                Variance::Invariant
            };
            relate(binder, argument, parameter, pool, nested)
        })
}

/// C# 2 requires exactly one substitution that permits the conversion (ECMA-334 4th ed
/// 25.6.4, Inference of type arguments). A vector can also implement the interface for
/// a reference element's base type (19.6, Arrays and the generic IList interface).
fn unique_array_interface(
    conversions: ReferenceConversions<'_>,
    array: &TypeSymbol,
    interface: &TypeSymbol,
    pool: &Pool<'_>,
) -> bool {
    let mut arguments: Vec<_> = pool.parameters.iter()
        .zip(&pool.inferred)
        .map(|(parameter, inferred)| inferred.clone().unwrap_or_else(|| parameter.as_type()))
        .collect();
    if !conversions.implicit(array, &substitute(interface, pool.parameters, &arguments)) {
        return false;
    }
    let object = TypeSymbol::special(SpecialType::Object);
    for (index, parameter) in pool.parameters.iter().enumerate() {
        if arguments[index] != object && involves(interface, core::slice::from_ref(parameter)) {
            let inferred = core::mem::replace(&mut arguments[index], object.clone());
            if conversions.implicit(array, &substitute(interface, pool.parameters, &arguments)) {
                return false;
            }
            arguments[index] = inferred;
        }
    }
    true
}

/// Matches the structure of an array element that is not known to be a reference type.
/// A matching type variable receives an exact bound (C# 3.0 spec, 7.4.2.8, Exact inferences).
fn infer_exact_array_element(argument: &TypeSymbol, parameter: &TypeSymbol, pool: &mut Pool<'_>) -> bool {
    match (argument, parameter) {
        (_, TypeSymbol::Parameter(variable)) if pool.parameters.contains(variable) => {
            pool.record(variable, argument)
        }
        (
            TypeSymbol::Array { element: actual, rank },
            TypeSymbol::Array { element: formal, rank: formal_rank },
        ) if rank == formal_rank => infer_exact_array_element(actual, formal, pool),
        (
            TypeSymbol::Instantiation { definition, arguments },
            TypeSymbol::Instantiation { definition: formal, arguments: parameters },
        ) if definition == formal && arguments.len() == parameters.len() => {
            arguments.iter().zip(parameters).all(|(a, p)| infer_exact_array_element(a, p, pool))
        }
        _ => true,
    }
}

/// Whether `IList<>`, `ICollection<>` or `IEnumerable<>` is the definition named -- the three the
/// array bullet lists, and only those three.
fn is_sequence_interface(definition: &[Box<str>]) -> bool {
    matches!(
        definition.iter().map(|part| &**part).collect::<Vec<_>>()[..],
        ["System", "Collections", "Generic", "IList" | "ICollection" | "IEnumerable"]
    )
}

/// Whether the parameter type contains a variable declared by the method being inferred.
pub(crate) fn involves(ty: &TypeSymbol, parameters: &[TypeParameterSymbol]) -> bool {
    match ty {
        TypeSymbol::Parameter(parameter) => parameters.contains(parameter),
        TypeSymbol::Instantiation { arguments, .. } => {
            arguments.iter().any(|argument| involves(argument, parameters))
        }
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => involves(element, parameters),
        TypeSymbol::Special(_) | TypeSymbol::Named(_) | TypeSymbol::Error => false,
    }
}

#[cfg(test)]
fn method_parameter(position: u32, name: &str) -> TypeSymbol {
    crate::TypeParameterOwner::SourceMethod { unit: 0, start: 0 }.parameter(position, name)
}

#[cfg(test)]
#[allow(clippy::items_after_statements)]
mod tests {
    use super::*;
    use crate::symbols::{Model, TypeInfo, TypeKind};
    use crate::types::TypeSymbol;

    fn method(type_parameters: &[&str], parameters: Vec<TypeSymbol>) -> MethodSymbol {
        MethodSymbol {
            is_accessor: false,
            is_operator: false,
            return_required_modifiers: Vec::new(),
            explicit_interface: None,
            name: "M".into(),
            return_type: TypeSymbol::special(SpecialType::Void),
            parameters,
            parameter_info: Vec::new(),
            is_static: true,
            is_params: false,
            is_vararg: false,
            is_virtual: false,
            is_abstract: false,
            is_override: false,
            is_sealed: false,
            accessibility: crate::symbols::Accessibility::Public,
            conditional: Vec::new(),
            sets_required_members: false,
            uninstantiated_parameters: None,
            type_parameters: crate::TypeParameterOwner::SourceMethod { unit: 0, start: 0 }
                .parameters(0, type_parameters.iter().copied()),
            type_parameter_constraints: Vec::new(),
        }
    }

    fn int() -> TypeSymbol {
        TypeSymbol::special(SpecialType::Int32)
    }

    fn string() -> TypeSymbol {
        TypeSymbol::special(SpecialType::String)
    }

    fn instantiation(name: &str, arguments: &[TypeSymbol]) -> TypeSymbol {
        TypeSymbol::Instantiation {
            definition: alloc::vec![name.to_owned().into_boxed_str()].into_boxed_slice(),
            arguments: arguments.to_vec().into(),
        }
    }

    #[test]
    fn the_pool_must_be_complete_and_consistent_and_each_failure_is_its_own() {
        let binder = Binder::new();
        let t = method_parameter(0, "T");
        let u = method_parameter(1, "U");
        let cases: [(&str, MethodSymbol, Vec<TypeSymbol>, Option<Vec<TypeSymbol>>); 8] = [
            (
                "one parameter, one argument",
                method(&["T"], alloc::vec![t.clone()]),
                alloc::vec![int()],
                Some(alloc::vec![int()]),
            ),
            (
                "two arguments agreeing",
                method(&["T"], alloc::vec![t.clone(), t.clone()]),
                alloc::vec![int(), int()],
                Some(alloc::vec![int()]),
            ),
            (
                "two arguments disagreeing -- INCONSISTENT",
                method(&["T"], alloc::vec![t.clone(), t.clone()]),
                alloc::vec![int(), string()],
                None,
            ),
            (
                "two parameters, one each",
                method(&["T", "U"], alloc::vec![t.clone(), u.clone()]),
                alloc::vec![int(), string()],
                Some(alloc::vec![int(), string()]),
            ),
            (
                "a parameter nothing mentions -- INCOMPLETE",
                method(&["T", "U"], alloc::vec![t.clone()]),
                alloc::vec![int()],
                None,
            ),
            (
                "no parameters at all -- INCOMPLETE",
                method(&["T"], Vec::new()),
                Vec::new(),
                None,
            ),
            (
                "argument count differs -- immediate failure",
                method(&["T"], alloc::vec![t.clone()]),
                alloc::vec![int(), int()],
                None,
            ),
            (
                "the null type infers nothing, so the pool is INCOMPLETE",
                method(&["T"], alloc::vec![t.clone()]),
                alloc::vec![TypeSymbol::special(SpecialType::Null)],
                None,
            ),
        ];
        for (label, symbol, arguments, expected) in cases {
            assert_eq!(
                infer_method_type_arguments(&binder, &symbol, &arguments),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn an_ordinary_parameter_beside_a_generic_one_infers_nothing_and_blocks_nothing() {
        let binder = Binder::new();
        let symbol = method(&["T"], alloc::vec![method_parameter(0, "T"), int()]);
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![string(), int()]),
            Some(alloc::vec![string()])
        );
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![string(), string()]),
            Some(alloc::vec![string()])
        );
    }

    #[test]
    fn an_array_parameter_peels_rank_by_rank_and_refuses_a_non_array() {
        let binder = Binder::new();
        let t = method_parameter(0, "T");
        let one = method(&["T"], alloc::vec![t.clone().into_array(1)]);
        assert_eq!(
            infer_method_type_arguments(&binder, &one, &alloc::vec![int().into_array(1)]),
            Some(alloc::vec![int()])
        );
        let two = method(&["T"], alloc::vec![t.clone().into_array(1).into_array(1)]);
        assert_eq!(
            infer_method_type_arguments(
                &binder,
                &two,
                &alloc::vec![int().into_array(1).into_array(1)]
            ),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_method_type_arguments(&binder, &one, &alloc::vec![int().into_array(2)]),
            None
        );
        assert_eq!(
            infer_method_type_arguments(&binder, &one, &alloc::vec![int()]),
            None
        );
    }

    #[test]
    fn an_array_parameter_takes_its_element_from_a_sequence_interface_and_only_those_three() {
        let binder = Binder::new();
        let symbol = method(&["T"], alloc::vec![method_parameter(0, "T").into_array(1)]);
        let sequence = |name: &str| TypeSymbol::Instantiation {
            definition: ["System", "Collections", "Generic", name]
                .iter()
                .map(|part| (*part).to_owned().into_boxed_str())
                .collect(),
            arguments: alloc::vec![int()].into(),
        };
        for name in ["IList", "ICollection", "IEnumerable"] {
            assert_eq!(
                infer_method_type_arguments(&binder, &symbol, &alloc::vec![sequence(name)]),
                Some(alloc::vec![int()]),
                "{name}"
            );
        }
        assert_eq!(
            infer_method_type_arguments(
                &binder,
                &symbol,
                &alloc::vec![TypeSymbol::Instantiation {
                    definition: ["System", "Collections", "Generic", "ISet"]
                        .iter()
                        .map(|part| (*part).to_owned().into_boxed_str())
                        .collect(),
                    arguments: alloc::vec![int()].into(),
                }]
            ),
            None
        );
    }

    #[test]
    fn a_constructed_parameter_matches_through_a_base_class_and_nests() {
        let mut model = Model::new();
        let mut box_definition = TypeInfo::new("", "Box`1", TypeKind::Class);
        box_definition.type_parameters = crate::TypeParameterOwner::SourceType(box_definition.name.clone()).parameters(0, ["T"].into_iter());
        model.insert(box_definition);
        let mut int_box = TypeInfo::new("", "IntBox", TypeKind::Class);
        int_box.base = Some(instantiation("Box", &[int()]));
        int_box.bases = alloc::vec![instantiation("Box", &[int()])];
        model.insert(int_box);
        let binder = Binder::with_model(model);

        let symbol = method(
            &["T"],
            alloc::vec![instantiation("Box", &[method_parameter(0, "T")])],
        );
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![instantiation("Box", &[int()])]),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_method_type_arguments(
                &binder,
                &symbol,
                &alloc::vec![TypeSymbol::Named(
                    alloc::vec!["IntBox".to_owned().into_boxed_str()].into_boxed_slice()
                )]
            ),
            Some(alloc::vec![int()])
        );
        let nested = method(
            &["T"],
            alloc::vec![instantiation(
                "Box",
                &[instantiation("Box", &[method_parameter(0, "T")])]
            )],
        );
        assert_eq!(
            infer_method_type_arguments(
                &binder,
                &nested,
                &alloc::vec![instantiation("Box", &[instantiation("Box", &[int()])])]
            ),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![string()]),
            None
        );
    }

    #[test]
    fn two_constructed_versions_of_one_interface_are_ambiguous_and_two_paths_to_one_are_not() {
        let mut model = Model::new();
        let mut interface = TypeInfo::new("", "IHas`1", TypeKind::Interface);
        interface.type_parameters = crate::TypeParameterOwner::SourceType(interface.name.clone()).parameters(0, ["T"].into_iter());
        model.insert(interface);

        let mut two_versions = TypeInfo::new("", "Both", TypeKind::Class);
        two_versions.bases = alloc::vec![
            instantiation("IHas", &[int()]),
            instantiation("IHas", &[string()]),
        ];
        model.insert(two_versions);

        let mut middle = TypeInfo::new("", "Middle", TypeKind::Class);
        middle.bases = alloc::vec![instantiation("IHas", &[int()])];
        model.insert(middle);
        let mut diamond = TypeInfo::new("", "Diamond", TypeKind::Class);
        diamond.base = Some(TypeSymbol::Named(
            alloc::vec!["Middle".to_owned().into_boxed_str()].into_boxed_slice(),
        ));
        diamond.bases = alloc::vec![
            TypeSymbol::Named(alloc::vec!["Middle".to_owned().into_boxed_str()].into_boxed_slice()),
            instantiation("IHas", &[int()]),
        ];
        model.insert(diamond);
        let binder = Binder::with_model(model);

        let symbol = method(
            &["T"],
            alloc::vec![instantiation("IHas", &[method_parameter(0, "T")])],
        );
        let named = |name: &str| {
            TypeSymbol::Named(alloc::vec![name.to_owned().into_boxed_str()].into_boxed_slice())
        };
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![named("Both")]),
            None,
            "two constructed versions -- more than one TX"
        );
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![named("Diamond")]),
            Some(alloc::vec![int()]),
            "two paths to ONE version is one TX"
        );
    }

    #[test]
    fn a_byref_parameter_relates_referent_to_referent() {
        let binder = Binder::new();
        let symbol = method(
            &["T"],
            alloc::vec![
                TypeSymbol::ByRef(Box::new(method_parameter(0, "T"))),
                method_parameter(0, "T"),
            ],
        );
        assert_eq!(
            infer_method_type_arguments(
                &binder,
                &symbol,
                &alloc::vec![TypeSymbol::ByRef(Box::new(int())), int()]
            ),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![int(), int()]),
            None
        );
    }

    #[test]
    fn the_expanded_form_relates_each_trailing_argument_to_the_element_type() {
        let binder = Binder::new();
        let mut symbol = method(&["T"], alloc::vec![method_parameter(0, "T").into_array(1)]);
        symbol.is_params = true;
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![int(), int(), int()]),
            None,
            "the normal form fails on argument count"
        );
        assert_eq!(
            infer_expanded_type_arguments(&binder, &symbol, &alloc::vec![int(), int(), int()]),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_expanded_type_arguments(&binder, &symbol, &alloc::vec![int(), string()]),
            None
        );
        symbol.is_params = false;
        assert_eq!(
            infer_expanded_type_arguments(&binder, &symbol, &alloc::vec![int(), int()]),
            None
        );
    }

    #[test]
    fn the_declaring_types_parameter_is_not_the_methods_and_is_never_inferred() {
        let binder = Binder::new();
        let symbol = method(
            &["T"],
            alloc::vec![method_parameter(0, "T"), crate::TypeParameterOwner::SourceType("Holder`1".into()).parameter(0, "T")],
        );
        assert_eq!(
            infer_method_type_arguments(&binder, &symbol, &alloc::vec![string(), int()]),
            Some(alloc::vec![string()]),
            "only the method parameter participates in inference"
        );
    }
}
