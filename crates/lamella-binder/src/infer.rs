//! Inference of a generic method's type arguments -- ECMA-334 4th ed **25.6.4**.

use crate::symbols::{MethodSymbol, Model};
use crate::special::SpecialType;
use crate::types::{TypeParameterSymbol, TypeSymbol};
use alloc::boxed::Box;
use alloc::vec::Vec;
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
    model: &Model,
    method: &MethodSymbol,
    arguments: &[TypeSymbol],
) -> Option<Vec<TypeSymbol>> {
    if method.type_parameters.is_empty() {
        return None;
    }
    if !method.accepts_normal_count(arguments.len()) {
        return None;
    }
    let mut pool = Pool::new(&method.type_parameters);
    for (argument, parameter) in arguments.iter().zip(&method.parameters) {
        if !relate(model, argument, parameter, &mut pool) {
            return None;
        }
    }
    pool.complete()
}

/// The type arguments inferred for a `params` `method` called in its EXPANDED form (17.5.1.4): each
/// trailing argument is related to the array's ELEMENT type. `None` when the method takes no
/// parameter array, cannot accept this many arguments expanded, or inference fails.
///
/// 25.6.4 orders the two forms -- normal first, expanded only if that fails -- and the caller keeps
/// that order. Written as a separate entry point rather than a flag, so the normal-form path stays
/// exactly the algorithm the clause describes.
///
/// **ONE NARROW GAP, STATED RATHER THAN LEFT TO BE FOUND.** The clause falls back to the expanded
/// form when *"type inference succeeds, AND the resultant method is applicable"* is false -- so it
/// covers inference SUCCEEDING and the closed method then failing to convert. The caller falls back
/// only when inference itself fails, because applicability is decided later by machinery that knows
/// nothing about this. Every shape reached so far fails in the NORMAL form first (`Sum(1)` against
/// `params T[]` fails the array rule before anything is inferred), so the gap has no known case;
/// it would under-accept, and loudly, if one appeared.
#[must_use]
pub(crate) fn infer_expanded_type_arguments(
    model: &Model,
    method: &MethodSymbol,
    arguments: &[TypeSymbol],
) -> Option<Vec<TypeSymbol>> {
    if method.type_parameters.is_empty() || !method.accepts_expanded_count(arguments.len()) {
        return None;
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
        if !relate(model, argument, parameter, &mut pool) {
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
}

impl<'a> Pool<'a> {
    fn new(parameters: &'a [TypeParameterSymbol]) -> Self {
        Self { parameters, inferred: alloc::vec![None; parameters.len()] }
    }

    fn record(&mut self, parameter: &TypeParameterSymbol, ty: &TypeSymbol) -> bool {
        let Some(index) = self.parameters.iter().position(|declared| declared == parameter) else {
            return false;
        };
        match &self.inferred[index] {
            Some(existing) => existing == ty,
            None => {
                self.inferred[index] = Some(ty.clone());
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

/// Relates one argument type `a` to one parameter type `p`, adding to `pool`. `false` means
/// *"type inference fails for the generic method"* -- distinct from relating successfully while
/// inferring nothing, which the clause is careful to call success.
fn relate(model: &Model, a: &TypeSymbol, p: &TypeSymbol, pool: &mut Pool<'_>) -> bool {
    let (mut a, mut p) = (a, p);
    loop {
        if !involves(p, pool.parameters) {
            return true;
        }
        // An argument with NO TYPE OF ITS OWN -- a `default` literal, or a conditional or switch
        // expression whose arms have no type in common -- is passed over as `null` is: it takes
        // the type of the parameter it is passed to, so it has none to offer while that type is
        // being inferred.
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
            TypeSymbol::Instantiation { .. } => return relate_constructed(model, a, p, pool),
            TypeSymbol::ByRef(parameter_element) => match a {
                TypeSymbol::ByRef(argument_element) => {
                    a = argument_element;
                    p = parameter_element;
                }
                _ => return false,
            },
            TypeSymbol::Pointer(parameter_element) => match a {
                TypeSymbol::Pointer(argument_element) => {
                    a = argument_element;
                    p = parameter_element;
                }
                _ => return false,
            },
            TypeSymbol::Special(_) | TypeSymbol::Named(_) | TypeSymbol::Error => return true,
        }
    }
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
fn relate_constructed(model: &Model, a: &TypeSymbol, p: &TypeSymbol, pool: &mut Pool<'_>) -> bool {
    let TypeSymbol::Instantiation {
        definition,
        arguments: parameter_arguments,
    } = p
    else {
        return false;
    };
    let mut found: Vec<Vec<TypeSymbol>> = Vec::new();
    let mut visited: Vec<TypeSymbol> = Vec::new();
    let mut pending: Vec<TypeSymbol> = alloc::vec![a.clone()];
    while let Some(current) = pending.pop() {
        if visited.contains(&current) {
            continue;
        }
        visited.push(current.clone());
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
    let arguments = arguments.clone();
    parameter_arguments
        .iter()
        .zip(&arguments)
        .all(|(parameter, argument)| relate(model, argument, parameter, pool))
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
fn involves(ty: &TypeSymbol, parameters: &[TypeParameterSymbol]) -> bool {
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
            return_tuple_names: Vec::new(),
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
            arguments: arguments.to_vec().into_boxed_slice(),
        }
    }

    #[test]
    fn the_pool_must_be_complete_and_consistent_and_each_failure_is_its_own() {
        let model = Model::new();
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
                infer_method_type_arguments(&model, &symbol, &arguments),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn an_ordinary_parameter_beside_a_generic_one_infers_nothing_and_blocks_nothing() {
        let model = Model::new();
        let symbol = method(&["T"], alloc::vec![method_parameter(0, "T"), int()]);
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![string(), int()]),
            Some(alloc::vec![string()])
        );
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![string(), string()]),
            Some(alloc::vec![string()])
        );
    }

    #[test]
    fn an_array_parameter_peels_rank_by_rank_and_refuses_a_non_array() {
        let model = Model::new();
        let t = method_parameter(0, "T");
        let one = method(&["T"], alloc::vec![t.clone().into_array(1)]);
        assert_eq!(
            infer_method_type_arguments(&model, &one, &alloc::vec![int().into_array(1)]),
            Some(alloc::vec![int()])
        );
        let two = method(&["T"], alloc::vec![t.clone().into_array(1).into_array(1)]);
        assert_eq!(
            infer_method_type_arguments(
                &model,
                &two,
                &alloc::vec![int().into_array(1).into_array(1)]
            ),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_method_type_arguments(&model, &one, &alloc::vec![int().into_array(2)]),
            None
        );
        assert_eq!(
            infer_method_type_arguments(&model, &one, &alloc::vec![int()]),
            None
        );
    }

    #[test]
    fn an_array_parameter_takes_its_element_from_a_sequence_interface_and_only_those_three() {
        let model = Model::new();
        let symbol = method(&["T"], alloc::vec![method_parameter(0, "T").into_array(1)]);
        let sequence = |name: &str| TypeSymbol::Instantiation {
            definition: ["System", "Collections", "Generic", name]
                .iter()
                .map(|part| (*part).to_owned().into_boxed_str())
                .collect(),
            arguments: alloc::vec![int()].into_boxed_slice(),
        };
        for name in ["IList", "ICollection", "IEnumerable"] {
            assert_eq!(
                infer_method_type_arguments(&model, &symbol, &alloc::vec![sequence(name)]),
                Some(alloc::vec![int()]),
                "{name}"
            );
        }
        assert_eq!(
            infer_method_type_arguments(
                &model,
                &symbol,
                &alloc::vec![TypeSymbol::Instantiation {
                    definition: ["System", "Collections", "Generic", "ISet"]
                        .iter()
                        .map(|part| (*part).to_owned().into_boxed_str())
                        .collect(),
                    arguments: alloc::vec![int()].into_boxed_slice(),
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

        let symbol = method(
            &["T"],
            alloc::vec![instantiation("Box", &[method_parameter(0, "T")])],
        );
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![instantiation("Box", &[int()])]),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_method_type_arguments(
                &model,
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
                &model,
                &nested,
                &alloc::vec![instantiation("Box", &[instantiation("Box", &[int()])])]
            ),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![string()]),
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

        let symbol = method(
            &["T"],
            alloc::vec![instantiation("IHas", &[method_parameter(0, "T")])],
        );
        let named = |name: &str| {
            TypeSymbol::Named(alloc::vec![name.to_owned().into_boxed_str()].into_boxed_slice())
        };
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![named("Both")]),
            None,
            "two constructed versions -- more than one TX"
        );
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![named("Diamond")]),
            Some(alloc::vec![int()]),
            "two paths to ONE version is one TX"
        );
    }

    #[test]
    fn a_byref_parameter_relates_referent_to_referent() {
        let model = Model::new();
        let symbol = method(
            &["T"],
            alloc::vec![
                TypeSymbol::ByRef(Box::new(method_parameter(0, "T"))),
                method_parameter(0, "T"),
            ],
        );
        assert_eq!(
            infer_method_type_arguments(
                &model,
                &symbol,
                &alloc::vec![TypeSymbol::ByRef(Box::new(int())), int()]
            ),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![int(), int()]),
            None
        );
    }

    #[test]
    fn the_expanded_form_relates_each_trailing_argument_to_the_element_type() {
        let model = Model::new();
        let mut symbol = method(&["T"], alloc::vec![method_parameter(0, "T").into_array(1)]);
        symbol.is_params = true;
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![int(), int(), int()]),
            None,
            "the normal form fails on argument count"
        );
        assert_eq!(
            infer_expanded_type_arguments(&model, &symbol, &alloc::vec![int(), int(), int()]),
            Some(alloc::vec![int()])
        );
        assert_eq!(
            infer_expanded_type_arguments(&model, &symbol, &alloc::vec![int(), string()]),
            None
        );
        symbol.is_params = false;
        assert_eq!(
            infer_expanded_type_arguments(&model, &symbol, &alloc::vec![int(), int()]),
            None
        );
    }

    #[test]
    fn the_declaring_types_parameter_is_not_the_methods_and_is_never_inferred() {
        let model = Model::new();
        let symbol = method(
            &["T"],
            alloc::vec![method_parameter(0, "T"), crate::TypeParameterOwner::SourceType("Holder`1".into()).parameter(0, "T")],
        );
        assert_eq!(
            infer_method_type_arguments(&model, &symbol, &alloc::vec![string(), int()]),
            Some(alloc::vec![string()]),
            "only the method parameter participates in inference"
        );
    }
}
