//! Implicit conversions (ECMA-334 1st ed, 13.1).

use crate::bound::Binder;
use crate::special::SpecialType;
use crate::symbols::{Model, TypeKind, Variance};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::version::LanguageVersion;

/// Whether `ty` is BY-REF-LIKE -- a `ref struct` (C# 7.2), declared here or imported.
///
/// An INSTANTIATION answers by its DEFINITION, under the arity-mangled name the model keys it
/// by: `Span<byte>` is by-ref-like because `` Span`1 `` is. Looking it up unmangled finds nothing
/// and answers `false` for every generic ref struct there is, which is the whole population that
/// matters.
#[must_use]
pub fn is_by_ref_like(model: &Model, ty: &TypeSymbol) -> bool {
    let definition = match ty {
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => crate::symbols::definition_symbol(definition, arguments.len()),
        other => other.clone(),
    };
    model
        .get_by_symbol(&definition)
        .is_some_and(|info| info.is_by_ref_like)
}

/// Whether `to` is a target a value would have to BOX to reach.
fn is_reference_target(model: &Model, to: &TypeSymbol) -> bool {
    match to {
        TypeSymbol::Special(SpecialType::Object | SpecialType::String) => true,
        TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. } => matches!(
            model.get_by_symbol(to).map(|info| info.kind),
            Some(TypeKind::Class | TypeKind::Interface | TypeKind::Delegate)
        ),
        _ => false,
    }
}

/// Whether an implicit conversion exists from `from` to `to`, including the
/// reference conversions that walk `model`'s inheritance graph (13.1).
#[must_use]
pub fn converts(model: &Model, from: &TypeSymbol, to: &TypeSymbol) -> bool {
    converts_at_version(model, from, to, model.language_version)
}

/// The value conversion relation under an explicitly selected language version.
pub(crate) fn converts_at_version(
    model: &Model,
    from: &TypeSymbol,
    to: &TypeSymbol,
    version: LanguageVersion,
) -> bool {
    if matches!(from, TypeSymbol::Special(SpecialType::Void)) {
        return false;
    }
    // A pointer does not convert to object, which the reference conversions below would otherwise
    // admit for any source: no conversion exists between a pointer type and object (ECMA-334 2nd ed
    // 25.2, Pointer types).
    if is_pointer(from) && is_object(to) {
        return false;
    }
    if matches!(from, TypeSymbol::Named(parts) if parts.len() == 1 && &**parts.first().expect("len checked") == "__arglist")
    {
        return false;
    }
    if let TypeSymbol::ByRef(element) = to {
        return from == element.as_ref();
    }
    if is_by_ref_like(model, from) && is_reference_target(model, to) {
        return false;
    }
    // Fourth-edition 11.3.1 and seventh-edition 10.2.9 give T? the same boxing
    // targets as T. Decide this here so overload selection and applied conversions
    // use the same relation, including interfaces implemented by T.
    if let Some(underlying) = nullable_underlying(from)
        && is_reference_target(model, to)
        && converts_at_version(model, underlying, to, version)
    {
        return true;
    }
    if matches!(from, TypeSymbol::Special(SpecialType::Null)) {
        return is_reference_type(model, to)
            || matches!(to, TypeSymbol::Special(SpecialType::Null))
            || matches!(to, TypeSymbol::Pointer(_))
            || nullable_underlying(to).is_some();
    }
    // A predefined implicit conversion from S to T also converts S and S? to T?.
    // Unwrapping S? to a non-nullable T requires an explicit conversion
    // (ECMA-334 4th ed 13.7.2, Nullable conversions).
    if let Some(target) = nullable_underlying(to) {
        let source = nullable_underlying(from).unwrap_or(from);
        return has_implicit_conversion(source, target);
    }
    has_implicit_conversion(from, to)
        || reference_conversion(ReferenceConversions::new(model, version), from, to, &mut Vec::new())
}

/// The UNDERLYING type of `T?`, or `None` when `ty` is not a nullable value type.
///
/// `T?` is `System.Nullable<T>` and they denote the same type (ECMA-334 4th ed 11.4), so this is a
/// question about the definition's NAME -- the binder holds no separate nullable representation and
/// this is the one place that recognizes the shape.
#[must_use]
pub fn nullable_underlying(ty: &TypeSymbol) -> Option<&TypeSymbol> {
    let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = ty
    else {
        return None;
    };
    if arguments.len() != 1 {
        return None;
    }
    matches!(&definition[..], [namespace, name]
        if &**namespace == "System" && &**name == "Nullable")
    .then(|| &arguments[0])
}

/// Every delegate type derives from `System.MulticastDelegate` (and so `System.Delegate`),
/// an implicit reference conversion the reference model does not spell out -- so a delegate
/// argument satisfies a `Delegate` parameter (e.g. `Delegate.Combine`).
fn delegate_to_base(model: &Model, from: &TypeSymbol, to: &TypeSymbol) -> bool {
    (is_system_type(to, "Delegate") || is_system_type(to, "MulticastDelegate"))
        && model
            .get_by_symbol(from)
            .is_some_and(|info| info.kind == TypeKind::Delegate)
}

/// Whether `ty` is the named BCL type `System.<name>`.
fn is_system_type(ty: &TypeSymbol, name: &str) -> bool {
    matches!(ty, TypeSymbol::Named(parts)
        if parts.len() == 2 && &*parts[0] == "System" && &*parts[1] == name)
}

/// Tests the binder's predefined cast relation. In C# 1-7.3, explicit conversions include
/// implicit conversions (ECMA-334 2nd ed 13.2; 4th ed 13.2; C# 3.0 spec, 6.2;
/// C# 4.0 spec, 6.2; ECMA-334 5th ed 11.3; 6th ed 10.3; 7th ed 10.3). In addition
/// to the implicit relation and its reverse, this checks numeric pairs, object
/// endpoints, enums, interfaces, and arrays, subject to the language version's unboxing
/// sources. Pointer conversions for those versions follow ECMA-334 2nd ed 25.4; 4th ed 27.4;
/// C# 3.0 spec, 18.4; C# 4.0 spec, 18.4; ECMA-334 5th ed 23.5; 6th ed 22.5;
/// 7th ed 23.5.
#[must_use]
pub fn can_cast(model: &Model, from: &TypeSymbol, to: &TypeSymbol) -> bool {
    can_cast_in(ReferenceConversions::new(model, model.language_version), from, to)
}

fn can_cast_in(scope: ReferenceConversions<'_>, from: &TypeSymbol, to: &TypeSymbol) -> bool {
    let model = scope.model;
    if (is_by_ref_like(model, from) && is_reference_target(model, to))
        || (is_by_ref_like(model, to) && is_reference_target(model, from))
    {
        return false;
    }
    // ECMA-334 2nd ed 13.2.4 lists object, System.ValueType, and implemented
    // interfaces as unboxing sources, without System.Enum. ECMA-334 4th ed 13.2.4
    // and 11.3.2 add System.Enum for enum types, as do C# 3.0 spec, 6.2.5;
    // C# 4.0 spec, 6.2.5; ECMA-334 5th ed 11.3.6; 6th ed 10.3.6; 7th ed 10.3.7.
    // These clauses cover C# 1-7.3. Apply the C# 1 gate before reversing implicit conversions.
    if model.language_version < LanguageVersion::CSharp2
        && is_system_type(from, "Enum")
        && is_enum(model, to)
    {
        return false;
    }
    let implicit = |a: &TypeSymbol, b: &TypeSymbol| match scope.binder {
        Some(_) => scope.implicit(a, b),
        None => converts(model, a, b),
    };
    implicit(from, to)
        || implicit(to, from)
        || (is_numeric_type(from) && is_numeric_type(to))
        // A pointer type casts neither to nor from object: no conversion exists between a pointer
        // type and object (ECMA-334 2nd ed 25.2, Pointer types).
        || (is_object(from) && !is_pointer(to))
        || (is_object(to) && !is_pointer(from))
        || enum_cast(model, from, to)
        || interface_cast(model, from, to)
        || pointer_cast(from, to)
        || match (from, to) {
            // For C# 1-7.3, matching ranks and explicit reference element conversions are required
            // by ECMA-334 2nd ed 13.2.3; 4th ed 13.2.3; C# 3.0 spec, 6.2.4;
            // C# 4.0 spec, 6.2.4; ECMA-334 5th ed 11.3.5; 6th ed 10.3.5; 7th ed 10.3.5.
            (
                TypeSymbol::Array { element: from_element, rank: from_rank },
                TypeSymbol::Array { element: to_element, rank: to_rank },
            ) => from_rank == to_rank && scope.explicit(from_element, to_element),
            (
                TypeSymbol::Array { element, rank: 1 },
                TypeSymbol::Instantiation { definition, arguments },
            )
            | (
                TypeSymbol::Instantiation { definition, arguments },
                TypeSymbol::Array { element, rank: 1 },
            ) => {
                // In C# 2-4, explicit conversions between a one-dimensional array and IList<T>
                // or its base interfaces follow ECMA-334 4th ed 13.2.3;
                // C# 3.0 spec, 6.2.4; C# 4.0 spec, 6.2.4. ECMA-334 5th ed 11.3.5;
                // 6th ed 10.3.5; 7th ed 10.3.5 also include IReadOnlyList<T>
                // and its base interfaces for C# 5-7.3. array_interface admits them from C# 5.
                array_interface(model, definition, model.language_version)
                    && matches!(&arguments[..], [argument]
                        if scope.explicit(element, argument))
            }
            _ => false,
        }
}

/// The reference-type part of `can_cast`, used for predefined reference equality.
/// Both endpoints must be reference types, excluding boxing and unboxing from this relation
/// (ECMA-334 2nd ed 14.9.6; 4th ed 14.9.6; C# 3.0 spec, 7.9.6; C# 4.0 spec, 7.10.6;
/// ECMA-334 5th ed 12.11.7; 6th ed 11.11.7; 7th ed 12.12.7, covering C# 1-7.3).
pub(crate) fn reference_equality_conversion(
    model: &Model,
    from: &TypeSymbol,
    to: &TypeSymbol,
) -> bool {
    ReferenceConversions::new(model, model.language_version).explicit(from, to)
}

/// Reference conversions carry the same type parameter scope through nested type arguments.
#[derive(Clone, Copy)]
pub(crate) struct ReferenceConversions<'a> {
    model: &'a Model,
    version: LanguageVersion,
    binder: Option<&'a Binder>,
}

impl<'a> ReferenceConversions<'a> {
    fn new(model: &'a Model, version: LanguageVersion) -> Self {
        Self { model, version, binder: None }
    }

    pub(crate) fn in_scope(binder: &'a Binder) -> Self {
        Self { model: binder.model(), version: binder.language_version(), binder: Some(binder) }
    }

    fn is_reference(self, ty: &TypeSymbol) -> bool {
        match self.binder {
            Some(binder) => binder.satisfies_reference_type_constraint(ty),
            None => is_reference_type(self.model, ty),
        }
    }

    pub(crate) fn implicit(self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        identity_or_reference_conversion(self, from, to, &mut Vec::new())
    }

    pub(crate) fn explicit(self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        if !self.is_reference(from) || !self.is_reference(to) {
            return from != to && (self.implicit(from, to) || self.implicit(to, from));
        }
        if let Some(binder) = self.binder {
            let from_parameter = binder.constraints_of_type_parameter(from).is_some();
            let to_parameter = binder.constraints_of_type_parameter(to).is_some();
            if from_parameter || to_parameter {
                return self.implicit(from, to)
                    || self.implicit(to, from)
                    || (!from_parameter && is_interface(self.model, from))
                    || (!to_parameter && is_interface(self.model, to));
            }
        }
        can_cast_in(self, from, to)
            || (self.version >= LanguageVersion::CSharp8 && explicit_delegate_variance(self, from, to))
    }
}

/// Two constructions of one delegate type can share a reference even when neither
/// converts implicitly to the other. An invariant argument must match exactly.
pub(crate) fn explicit_delegate_variance(
    scope: ReferenceConversions<'_>,
    from: &TypeSymbol,
    to: &TypeSymbol,
) -> bool {
    let (
        TypeSymbol::Instantiation { definition: source, arguments: from_args },
        TypeSymbol::Instantiation { definition: target, arguments: to_args },
    ) = (from, to) else {
        return false;
    };
    if source != target || from_args.len() != to_args.len() {
        return false;
    }
    let definition = crate::symbols::definition_symbol(source, from_args.len());
    let Some(info) = scope.model.get_by_symbol(&definition) else { return false };
    info.kind == TypeKind::Delegate && from_args.iter().zip(to_args).enumerate().all(|(i, (a, b))| {
        a == b || match info.type_parameter_variance.get(i) {
            Some(Variance::Covariant) => scope.explicit(a, b),
            Some(Variance::Contravariant) => scope.is_reference(a) && scope.is_reference(b),
            _ => false,
        }
    })
}

/// A pointer can be cast to another pointer or to one of the integer types
/// listed for pointer conversions. The reverse casts are also valid
/// (ECMA-334 2nd ed 25.4, Pointer conversions).
fn pointer_cast(from: &TypeSymbol, to: &TypeSymbol) -> bool {
    let from_ptr = matches!(from, TypeSymbol::Pointer(_));
    let to_ptr = matches!(to, TypeSymbol::Pointer(_));
    (from_ptr && (to_ptr || is_pointer_integer(to)))
        || (to_ptr && (from_ptr || is_pointer_integer(from)))
}

/// The list excludes `char` (ECMA-334 2nd ed 25.4, Pointer conversions).
/// It includes both native integers when the library supports them
/// (C# 11.0 proposal, Numeric IntPtr, 23.5.1, General).
fn is_pointer_integer(ty: &TypeSymbol) -> bool {
    matches!(
        ty,
        TypeSymbol::Special(
            SpecialType::SByte
                | SpecialType::Byte
                | SpecialType::Int16
                | SpecialType::UInt16
                | SpecialType::Int32
                | SpecialType::UInt32
                | SpecialType::NInt
                | SpecialType::NUInt
                | SpecialType::Int64
                | SpecialType::UInt64
        )
    )
}

/// The explicit conversions involving enums (13.2.2): an enum to and from any
/// integral type, and an enum to another enum.
fn enum_cast(model: &Model, from: &TypeSymbol, to: &TypeSymbol) -> bool {
    let from_enum = is_enum(model, from);
    let to_enum = is_enum(model, to);
    (from_enum && (to_enum || is_numeric_type(to))) || (to_enum && is_numeric_type(from))
}

fn is_enum(model: &Model, ty: &TypeSymbol) -> bool {
    model
        .get_by_symbol(ty)
        .is_some_and(|info| info.kind == TypeKind::Enum)
}

/// Tests explicit reference conversions between interfaces, between an interface and an unsealed
/// class, and from an interface implemented by System.Array to an array type (ECMA-334 2nd ed
/// 13.2.3, Explicit reference conversions). The implicit conversion check handles an interface
/// implemented by a sealed class.
fn interface_cast(model: &Model, from: &TypeSymbol, to: &TypeSymbol) -> bool {
    if matches!(to, TypeSymbol::Array { .. }) {
        return array_implements_interface(model, from);
    }
    let from_interface = is_interface(model, from);
    let to_interface = is_interface(model, to);
    if from_interface && to_interface {
        return true;
    }
    if from_interface {
        return is_unsealed_class(model, to);
    }
    if to_interface {
        return is_unsealed_class(model, from);
    }
    false
}

fn is_interface(model: &Model, ty: &TypeSymbol) -> bool {
    model
        .get_by_symbol(ty)
        .is_some_and(|info| info.kind == TypeKind::Interface)
}

/// A class that is not `sealed`, so a type derived from it could still implement an interface it
/// does not. A struct and an enum are implicitly sealed and answer false.
fn is_unsealed_class(model: &Model, ty: &TypeSymbol) -> bool {
    model
        .get_by_symbol(ty)
        .is_some_and(|info| info.kind == TypeKind::Class && !info.is_sealed)
}

fn is_numeric_type(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Special(special) if special.is_numeric())
}

/// Tests the interface's identity against System.Array's recorded bases. The assembly owner
/// distinguishes the recorded interface from a same-named source declaration.
fn array_implements_interface(model: &Model, interface: &TypeSymbol) -> bool {
    let Some(target) = model.get_by_symbol(interface) else {
        return false;
    };
    if target.kind != TypeKind::Interface {
        return false;
    }
    if model.array_base_types.is_empty()
        && model.get("System", "Object").is_some_and(|object| !object.is_external)
        && model.get("System", "Array").is_some_and(|array| !array.is_external)
    {
        let array = TypeSymbol::Named(["System".into(), "Array".into()].into());
        return is_base_type_of(model, interface, &array);
    }
    model.array_base_types.iter().any(|(base, owner)| {
        base == interface && owner.is_some() && target.assembly == *owner
    })
}

fn is_object(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Special(SpecialType::Object))
}

/// Whether `ty` is a pointer type, which converts neither to nor from `object` (ECMA-334 2nd ed
/// 25.2, Pointer types).
fn is_pointer(ty: &TypeSymbol) -> bool {
    matches!(ty, TypeSymbol::Pointer(_))
}

/// Whether `ty` is a reference type (4.2) -- the test array covariance (13.1.4) applies to
/// both element types: `object`/`string`, any array, or a class/interface/delegate; never a
/// value type (numeric/bool/char/struct/enum) or pointer.
pub(crate) fn is_reference_type(model: &Model, ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Parameter(_) => false,
        TypeSymbol::Special(special) => {
            matches!(special, SpecialType::Object | SpecialType::String)
        }
        TypeSymbol::Array { .. } => true,
        TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. } => {
            model.get_by_symbol(ty).is_some_and(|info| {
                matches!(
                    info.kind,
                    TypeKind::Class | TypeKind::Interface | TypeKind::Delegate
                )
            })
        }
        TypeSymbol::Pointer(_) | TypeSymbol::ByRef(_) | TypeSymbol::Error => false,
    }
}

/// Identity or an implicit reference conversion, excluding boxing, numeric and
/// user-defined conversions even when this is an element of a larger conversion.
fn identity_or_reference_conversion(
    scope: ReferenceConversions<'_>,
    from: &TypeSymbol,
    to: &TypeSymbol,
    path: &mut Vec<(TypeSymbol, TypeSymbol)>,
) -> bool {
    // A reference-constrained parameter converts to a parameter it depends on,
    // even if the latter has no reference-type constraint (ECMA-334 7th ed 10.2.12).
    from == to
        || (scope.is_reference(from)
            && (scope.is_reference(to)
                || scope.binder.is_some_and(|b| b.constraints_of_type_parameter(to).is_some()))
            && reference_conversion(scope, from, to, path))
}

/// Reference conversions, and boxing through an implemented interface. Only the
/// outer conversion may box: array elements and variant arguments recurse through
/// identity or reference conversions.
fn reference_conversion(
    scope: ReferenceConversions<'_>,
    from: &TypeSymbol,
    to: &TypeSymbol,
    path: &mut Vec<(TypeSymbol, TypeSymbol)>,
) -> bool {
    if is_object(to) {
        return true;
    }
    if path.iter().any(|(source, target)| source == from && target == to) {
        return false;
    }
    path.push((from.clone(), to.clone()));
    let answer = reference_conversion_inner(scope, from, to, path);
    path.pop();
    answer
}

fn reference_conversion_inner(
    scope: ReferenceConversions<'_>,
    from: &TypeSymbol,
    to: &TypeSymbol,
    path: &mut Vec<(TypeSymbol, TypeSymbol)>,
) -> bool {
    if let Some(binder) = scope.binder {
        if let Some(constraints) = binder.constraints_of_type_parameter(from) {
            return constraints.types.iter().any(|bound| {
                bound == to || reference_conversion(scope, bound, to, path)
            });
        }
        if binder.constraints_of_type_parameter(to).is_some() {
            return false;
        }
    }
    if delegate_to_base(scope.model, from, to) {
        return true;
    }
    if let TypeSymbol::Array {
        element: from_element,
        rank: from_rank,
    } = from
    {
        if let TypeSymbol::Array {
            element: to_element,
            rank: to_rank,
        } = to
        {
            return from_rank == to_rank
                && identity_or_reference_conversion(scope, from_element, to_element, path);
        }
        let named_array = is_system_type(to, "Array");
        if scope.version == LanguageVersion::CSharp1 && !named_array {
            // The only direct interface target is System.ICloneable (ECMA-334 2nd ed 13.1.4,
            // Implicit reference conversions).
            return is_system_type(to, "ICloneable") && array_implements_interface(scope.model, to);
        }
        // Arrays inherit the interfaces of System.Array (ECMA-334 4th ed 13.1.4,
        // C# 3.0 spec, 12.1.1 and 8.8.4, C# 4.0 spec, 6.1.6, ECMA-334 5th ed 11.2.7,
        // 6th ed 10.2.8, 7th ed 10.2.8).
        if let Some(target) = scope.model.get_by_symbol(to) {
            if (named_array || target.kind == TypeKind::Interface)
                && scope.model.array_base_types.iter().any(|(base, owner)| {
                    owner.is_some() && target.assembly == *owner
                        && (base == to || variant_conversion(scope, base, to, path))
                })
            {
                return true;
            }
            if named_array && scope.model.array_base_types.is_empty() {
                // A compilation of the core library declares both Object and Array.
                return !target.is_external
                    && scope.model.get("System", "Object").is_some_and(|object| !object.is_external);
            }
        } else if named_array {
            return true;
        }
        if let TypeSymbol::Instantiation { definition, arguments } = to {
            return *from_rank == 1
                && array_interface(scope.model, definition, scope.version)
                && matches!(&arguments[..], [target]
                    if identity_or_reference_conversion(scope, from_element, target, path));
        }
        return false;
    }

    // In C# 1 an enum can box to object, System.ValueType or an implemented
    // interface (ECMA-334 2nd ed 13.1.5, Boxing conversions). The base type
    // search also finds System.Enum, which becomes a boxing target in C# 2
    // (ECMA-334 4th ed 13.1.5, Boxing conversions).
    if scope.version == LanguageVersion::CSharp1
        && is_system_type(to, "Enum")
        && is_enum(scope.model, from)
    {
        return false;
    }

    let mut stack = alloc::vec![from.clone()];
    let mut seen = Vec::new();
    while let Some(ty) = stack.pop() {
        if &ty == to || variant_conversion(scope, &ty, to, path) {
            return true;
        }
        if seen.contains(&ty) {
            continue;
        }
        if let Some(info) = scope.model.get_by_symbol(&ty) {
            stack.extend(info.bases.iter().cloned());
        }
        seen.push(ty);
    }
    false
}

/// The vector's generic interfaces, including their base interfaces, by edition.
pub(crate) fn array_interface(model: &Model, definition: &[Box<str>], version: LanguageVersion) -> bool {
    let name_matches = matches!(definition, [a, b, c, name]
        if &**a == "System" && &**b == "Collections" && &**c == "Generic"
            && ((version >= LanguageVersion::CSharp2
                    && matches!(&**name, "IList" | "ICollection" | "IEnumerable"))
                || (version >= LanguageVersion::CSharp5
                    && matches!(&**name, "IReadOnlyList" | "IReadOnlyCollection"))));
    if !name_matches {
        return false;
    }
    // A matching name in another assembly is not an interface implemented by an
    // array. Object identifies the core library, including one compiled from source.
    let symbol = crate::symbols::definition_symbol(definition, 1);
    model.get_by_symbol(&symbol).is_some_and(|info| {
        info.kind == TypeKind::Interface
            && model.get("System", "Object").is_some_and(|object| info.assembly == object.assembly)
    })
}

fn variant_conversion(
    scope: ReferenceConversions<'_>,
    from: &TypeSymbol,
    to: &TypeSymbol,
    path: &mut Vec<(TypeSymbol, TypeSymbol)>,
) -> bool {
    if scope.version < LanguageVersion::CSharp4 {
        return false;
    }
    let (
        TypeSymbol::Instantiation { definition: source, arguments: from_args },
        TypeSymbol::Instantiation { definition: target, arguments: to_args },
    ) = (from, to) else {
        return false;
    };
    if source != target || from_args.len() != to_args.len() {
        return false;
    }
    let definition = crate::symbols::definition_symbol(source, from_args.len());
    let Some(info) = scope.model.get_by_symbol(&definition) else {
        return false;
    };
    if !matches!(info.kind, TypeKind::Interface | TypeKind::Delegate)
        || info.type_parameters.len() != from_args.len()
    {
        return false;
    }
    from_args.iter().zip(to_args).enumerate().all(|(index, (source, target))| {
        match info.type_parameter_variance.get(index).copied().unwrap_or(Variance::Invariant) {
            Variance::Invariant => source == target,
            Variance::Covariant => identity_or_reference_conversion(scope, source, target, path),
            Variance::Contravariant => identity_or_reference_conversion(scope, target, source, path),
        }
    })
}

/// Whether `base` is reachable from `derived` through the model's base list, transitively --
/// a base class, or an interface `derived` implements (the model carries both in `bases`).
///
/// This is declared inheritance, without array or variance conversions. The
/// restrictions on user-defined conversion operators ask about this base list.
fn is_base_type_of(model: &Model, base: &TypeSymbol, derived: &TypeSymbol) -> bool {
    let mut stack: Vec<TypeSymbol> = match model.get_by_symbol(derived) {
        Some(info) => info.bases.to_vec(),
        None => return false,
    };
    let mut seen: Vec<TypeSymbol> = Vec::new();
    while let Some(ty) = stack.pop() {
        if &ty == base {
            return true;
        }
        if seen.contains(&ty) {
            continue;
        }
        if let Some(info) = model.get_by_symbol(&ty) {
            stack.extend(info.bases.iter().cloned());
        }
        seen.push(ty);
    }
    false
}

/// Whether 17.9.3 forbids DECLARING a conversion operator between `from` and `to`, so no search
/// for one may answer for this pair: either side is `object` or an interface-type, or one is a
/// base type of the other. 17.9.3 gives the reason as well as the rule -- *"It is not possible to
/// redefine a pre-defined conversion. Thus, conversion operators are not allowed to convert from
/// or to `object` because implicit and explicit conversions already exist between `object` and
/// all other types. Likewise, neither the source nor the target types of a conversion can be a
/// base type of the other, since a conversion would then already exist"* -- and states the
/// consequence for interfaces directly: *"no user-defined transformations occur when converting
/// to an interface-type"*.
///
/// **This is deliberately NOT the general "a pre-defined conversion already exists" test**, which
/// is 17.9.3's fourth declaration rule but would be wrong here: `int` -> `decimal` is a standard
/// implicit NUMERIC conversion (13.1.2) that this compiler routes through `Decimal.op_Implicit`
/// because CIL has no primitive form for it, so a guard covering every pre-defined conversion
/// would silently drop every decimal conversion in the language. The reference cases above are
/// the ones where the search can otherwise answer with an operator whose return type merely
/// converts to the target -- and every type converts to `object`.
///
#[must_use]
pub fn no_conversion_operator_can_exist(
    model: &Model,
    from: &TypeSymbol,
    to: &TypeSymbol,
) -> bool {
    from == to
        || is_object(from)
        || is_object(to)
        || is_interface(model, from)
        || is_interface(model, to)
        || is_base_type_of(model, to, from)
        || is_base_type_of(model, from, to)
}

/// Whether a standard implicit conversion exists from `from` to `to`, using no
/// type hierarchy (13.1.1, 13.1.2, and to-`object`).
#[must_use]
pub fn has_implicit_conversion(from: &TypeSymbol, to: &TypeSymbol) -> bool {
    if from == to {
        return true;
    }
    // Every pointer type converts implicitly to void* (ECMA-334 2nd ed 25.4, Pointer conversions).
    if is_pointer(from) && matches!(to, TypeSymbol::Pointer(element) if element.is_void()) {
        return true;
    }
    // A pointer type is neither: it does not inherit from object, and it does not box (ECMA-334
    // 2nd ed 25.2, Pointer types), so it does not convert to object.
    if matches!(to, TypeSymbol::Special(SpecialType::Object)) {
        return !is_pointer(from);
    }
    if let (TypeSymbol::Special(source), TypeSymbol::Special(target)) = (from, to) {
        return implicit_numeric(*source, *target);
    }
    false
}

/// The implicit numeric conversions (13.1.2): widening between the numeric types,
/// including the integer-to-floating conversions (which may lose precision).
fn implicit_numeric(from: SpecialType, to: SpecialType) -> bool {
    if let Some(conversion) = crate::native_conversion(from, to) {
        return conversion.implicit;
    }
    use SpecialType::{
        Byte, Char, Decimal, Double, Int16, Int32, Int64, SByte, Single, UInt16, UInt32, UInt64,
    };
    matches!(
        (from, to),
        (SByte, Int16 | Int32 | Int64 | Single | Double | Decimal)
            | (
                Byte,
                Int16 | UInt16 | Int32 | UInt32 | Int64 | UInt64 | Single | Double | Decimal
            )
            | (Int16, Int32 | Int64 | Single | Double | Decimal)
            | (
                UInt16,
                Int32 | UInt32 | Int64 | UInt64 | Single | Double | Decimal
            )
            | (Int32, Int64 | Single | Double | Decimal)
            | (UInt32, Int64 | UInt64 | Single | Double | Decimal)
            | (Int64, Single | Double | Decimal)
            | (UInt64, Single | Double | Decimal)
            | (
                Char,
                UInt16 | Int32 | UInt32 | Int64 | UInt64 | Single | Double | Decimal
            )
            | (Single, Double)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(special: SpecialType) -> TypeSymbol {
        TypeSymbol::Special(special)
    }

    #[test]
    fn arrays_convert_to_interfaces_inherited_from_system_array() {
        use crate::symbols::TypeInfo;

        let mut model = Model::new();
        let interface = TypeSymbol::Named(["IArrayBase".into()].into());
        let mut array = TypeInfo::new("System", "Array", TypeKind::Class);
        array.assembly = Some("Core".into());
        array.is_external = true;
        array.bases.push(interface.clone());
        model.insert(array);
        model.record_array_bases(Some("Core"));
        let mut base = TypeInfo::new("", "IArrayBase", TypeKind::Interface);
        base.assembly = Some("Interfaces".into());
        base.is_external = true;
        model.insert(base);
        model.record_array_bases(None);
        for rank in [1, 2] {
            let source = t(SpecialType::Int32).into_array(rank);
            for version in [LanguageVersion::CSharp2, LanguageVersion::CSharp7_3, LanguageVersion::CSharp11] {
                assert!(ReferenceConversions::new(&model, version).implicit(&source, &interface));
            }
            assert!(!ReferenceConversions::new(&model, LanguageVersion::CSharp1)
                .implicit(&source, &interface));
        }
    }

    #[test]
    fn early_array_casts_use_the_interfaces_declared_by_a_source_core_library() {
        use crate::symbols::TypeInfo;

        let mut model = Model::new();
        model.language_version = LanguageVersion::CSharp1;
        model.insert(TypeInfo::new("System", "Object", TypeKind::Class));
        model.insert(TypeInfo::new("System", "ICloneable", TypeKind::Interface));
        model.insert(TypeInfo::new("", "IBase", TypeKind::Interface));
        model.insert(TypeInfo::new("", "IOther", TypeKind::Interface));
        let cloneable = TypeSymbol::Named(["System".into(), "ICloneable".into()].into());
        let base = TypeSymbol::Named(["IBase".into()].into());
        let other = TypeSymbol::Named(["IOther".into()].into());
        let mut array = TypeInfo::new("System", "Array", TypeKind::Class);
        array.bases.extend([cloneable.clone(), base.clone()]);
        model.insert(array);

        let vector = t(SpecialType::Int32).into_array(1);
        let scope = ReferenceConversions::new(&model, LanguageVersion::CSharp1);
        assert!(scope.implicit(&vector, &cloneable));
        assert!(!scope.implicit(&vector, &base));
        assert!(scope.explicit(&base, &vector));
        assert!(!scope.explicit(&other, &vector));
    }

    #[test]
    fn identity_always_converts() {
        assert!(has_implicit_conversion(
            &t(SpecialType::Int32),
            &t(SpecialType::Int32)
        ));
        assert!(has_implicit_conversion(
            &t(SpecialType::String),
            &t(SpecialType::String)
        ));
    }

    /// **THE DECIMAL ROW IS THE ONE THAT MATTERS.** `int` -> `decimal` is a standard implicit
    /// numeric conversion that this compiler routes through `Decimal.op_Implicit`, so a guard
    /// stated as "a pre-defined conversion already exists" rather than as 17.9.3's three reference
    /// cases drops every decimal conversion in the language -- measured, not predicted.
    #[test]
    fn only_the_reference_cases_foreclose_a_conversion_operator() {
        let model = Model::new();
        assert!(no_conversion_operator_can_exist(
            &model,
            &t(SpecialType::String),
            &t(SpecialType::Object)
        ));
        assert!(no_conversion_operator_can_exist(
            &model,
            &t(SpecialType::Object),
            &t(SpecialType::String)
        ));
        assert!(!no_conversion_operator_can_exist(
            &model,
            &t(SpecialType::Int32),
            &t(SpecialType::Decimal)
        ));
        assert!(!no_conversion_operator_can_exist(
            &model,
            &t(SpecialType::Decimal),
            &t(SpecialType::Int32)
        ));
        assert!(no_conversion_operator_can_exist(
            &model,
            &t(SpecialType::Decimal),
            &t(SpecialType::Decimal)
        ));
    }

    #[test]
    fn void_converts_to_nothing() {
        let model = Model::new();
        assert!(!converts(&model, &t(SpecialType::Void), &t(SpecialType::Object)));
        assert!(!converts(&model, &t(SpecialType::Void), &t(SpecialType::Int32)));
        assert!(!converts(&model, &t(SpecialType::Void), &t(SpecialType::Void)));
    }

    #[test]
    fn widening_numeric_conversions_exist_narrowing_do_not() {
        assert!(has_implicit_conversion(
            &t(SpecialType::Int32),
            &t(SpecialType::Int64)
        ));
        assert!(has_implicit_conversion(
            &t(SpecialType::Byte),
            &t(SpecialType::Int32)
        ));
        assert!(has_implicit_conversion(
            &t(SpecialType::Char),
            &t(SpecialType::Int32)
        ));
        assert!(has_implicit_conversion(
            &t(SpecialType::Int32),
            &t(SpecialType::Double)
        ));
        assert!(has_implicit_conversion(
            &t(SpecialType::Single),
            &t(SpecialType::Double)
        ));
        assert!(!has_implicit_conversion(
            &t(SpecialType::Int64),
            &t(SpecialType::Int32)
        ));
        assert!(!has_implicit_conversion(
            &t(SpecialType::Double),
            &t(SpecialType::Single)
        ));
        assert!(!has_implicit_conversion(
            &t(SpecialType::Int32),
            &t(SpecialType::Char)
        ));
        assert!(!has_implicit_conversion(
            &t(SpecialType::Int32),
            &t(SpecialType::Boolean)
        ));
    }

    #[test]
    fn pointer_casts_exclude_char_and_nonintegral_types() {
        let model = Model::new();
        let ptr = TypeSymbol::Pointer(alloc::boxed::Box::new(t(SpecialType::Byte)));
        let other_ptr = TypeSymbol::Pointer(alloc::boxed::Box::new(t(SpecialType::Int32)));
        assert!(can_cast(&model, &ptr, &other_ptr));
        for integer in [
            SpecialType::SByte,
            SpecialType::Byte,
            SpecialType::Int16,
            SpecialType::UInt16,
            SpecialType::Int32,
            SpecialType::UInt32,
            SpecialType::NInt,
            SpecialType::NUInt,
            SpecialType::Int64,
            SpecialType::UInt64,
        ] {
            assert!(can_cast(&model, &ptr, &t(integer)), "ptr -> {integer:?}");
            assert!(can_cast(&model, &t(integer), &ptr), "{integer:?} -> ptr");
        }
        for rejected in [
            SpecialType::Char,
            SpecialType::Single,
            SpecialType::Double,
            SpecialType::Decimal,
            SpecialType::Boolean,
        ] {
            assert!(
                !can_cast(&model, &ptr, &t(rejected)),
                "ptr -> {rejected:?} is CS0030"
            );
            assert!(
                !can_cast(&model, &t(rejected), &ptr),
                "{rejected:?} -> ptr is CS0030"
            );
        }
    }

    // ECMA-334 2nd ed 25.4, Pointer conversions.
    #[test]
    fn every_pointer_converts_implicitly_to_void_pointer() {
        let pointer = |ty| TypeSymbol::Pointer(alloc::boxed::Box::new(ty));
        let raw = pointer(t(SpecialType::Void));
        let typed = pointer(t(SpecialType::Int32));
        let indirect = pointer(typed.clone());
        let model = Model::new();
        for version in [LanguageVersion::CSharp1, LanguageVersion::CSharp2] {
            for source in [&typed, &indirect, &raw] {
                assert!(converts_at_version(&model, source, &raw, version));
            }
            for (source, target) in [(&raw, &typed), (&typed, &indirect), (&indirect, &pointer(raw.clone()))] {
                assert!(!converts_at_version(&model, source, target, version));
            }
        }
    }

    /// Pointer types do not inherit from object, and no conversion exists between a pointer type
    /// and object, implicit or explicit, in either direction (ECMA-334 2nd ed 25.2, Pointer types).
    #[test]
    fn a_pointer_converts_neither_to_nor_from_object() {
        let model = Model::new();
        let object = t(SpecialType::Object);
        for pointer in [
            TypeSymbol::Pointer(alloc::boxed::Box::new(t(SpecialType::Int32))),
            TypeSymbol::Pointer(alloc::boxed::Box::new(t(SpecialType::Void))),
        ] {
            assert!(!has_implicit_conversion(&pointer, &object), "{pointer:?} -> object");
            assert!(!converts(&model, &pointer, &object), "{pointer:?} -> object");
            assert!(!can_cast(&model, &pointer, &object), "({pointer:?})object");
            assert!(!can_cast(&model, &object, &pointer), "(object){pointer:?}");
            assert!(can_cast(&model, &pointer, &t(SpecialType::Int64)));
            assert!(converts(&model, &t(SpecialType::Null), &pointer));
        }
    }

    #[test]
    fn anything_converts_to_object() {
        assert!(has_implicit_conversion(
            &t(SpecialType::Int32),
            &t(SpecialType::Object)
        ));
        assert!(has_implicit_conversion(
            &t(SpecialType::String),
            &t(SpecialType::Object)
        ));
        let named = TypeSymbol::Named(["Widget".into()].into());
        assert!(has_implicit_conversion(&named, &t(SpecialType::Object)));
    }

    #[test]
    fn null_converts_to_an_instantiated_class_but_not_to_an_instantiated_struct() {
        use crate::symbols::{Model, TypeInfo, TypeKind};

        let mut model = Model::new();
        let mut boxed = TypeInfo::new("", "Box`1", TypeKind::Class);
        boxed.type_parameters = crate::TypeParameterOwner::SourceType(boxed.name.clone()).parameters(0, ["T"].into_iter());
        model.insert(boxed);
        let mut val = TypeInfo::new("", "Val`1", TypeKind::Struct);
        val.type_parameters = crate::TypeParameterOwner::SourceType(val.name.clone()).parameters(0, ["T"].into_iter());
        model.insert(val);

        let null = t(SpecialType::Null);
        let inst = |name: &str| TypeSymbol::Instantiation {
            definition: [name.into()].into(),
            arguments: [t(SpecialType::Int32)].into(),
        };

        assert!(
            converts(&model, &null, &inst("Box")),
            "an instantiated CLASS is a reference type, so `Box<int> b = null;` is legal"
        );
        assert!(
            !converts(&model, &null, &inst("Val")),
            "an instantiated STRUCT is a value type and holds no null"
        );
        assert!(!converts(&model, &null, &inst("Absent")));
        assert!(
            !converts(
                &model,
                &null,
                &TypeSymbol::Instantiation {
                    definition: ["Box".into()].into(),
                    arguments: [t(SpecialType::Int32), t(SpecialType::Int32)].into(),
                }
            ),
            "Box`2 is not Box`1"
        );
    }
}
