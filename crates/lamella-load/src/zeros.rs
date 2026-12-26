//! The first values of fields whose type is a constructed structure, as `KeyValuePair<string, int>` is.
//!
//! A new object has each field at the zero of its type (ECMA-335 6th ed III.4.21, newobj), and a static field begins there too.
//! The zero of a structure is an instance of it whose fields are at their zeros. The load gives a field of a plain structure that
//! zero where it lays the types of an assembly out. The constructed types are made after that, so a field of one still has null
//! then, in whatever type it stands, and [`fill`] puts its zero there: for the objects of a plain class, of a constructed one and
//! of the classes below these, for the structures that have such a field, for the static fields, and for the elements of an array
//! that a generic body makes.
//!
//! An enum that a generic type declares is a constructed type as well. Its zero is that of its number, which is how the
//! interpreter holds the value of an enum. A field of a nullable type keeps null, which is how it holds a nullable value that
//! has none.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use lamella_cil_runtime::{Module, TypeId, Value};
use lamella_generics::{Program, TypeArg, TypeAt};
use lamella_metadata::{Assembly, Field, SigType};

use super::{generic_definition_rows, is_enum_type};
use super::monomorphize::DefinitionSource;
use super::settle::{Arguments, Constructed, type_of};

/// A type of the module whose fields are read: its declaration, with what its type parameters stand for.
struct Holder {
    type_id: TypeId,
    of: TypeAt,
}

/// A field that waits for the zero of `structure`.
struct Waiting {
    holder: TypeId,
    place: Place,
    structure: TypeId,
}

#[derive(Clone, Copy)]
enum Place {
    /// A slot of the holder's objects.
    Instance(usize),
    /// A slot of the module's static storage.
    Static(usize),
}

/// Gives each field whose type is a constructed structure the zero of that structure, and the elements of the arrays that a
/// generic body makes of one.
///
/// `sources` are the assemblies of the load, and `constructed` the constructed types that it made of their definitions.
pub(crate) fn fill(module: &mut Module, sources: &[DefinitionSource<'_>], constructed: &[Constructed]) {
    let structures = constructed.iter().map(|made| made.type_id).filter(|&type_id| is_plainly_held(module, type_id));
    let mut finished: Vec<TypeId> = structures.collect();
    if finished.is_empty() {
        return;
    }
    let is_enum = |made: &&Constructed| {
        let assembly = &sources[made.definition.0].assembly;
        assembly.type_def(made.definition.1).is_some_and(|type_def| is_enum_type(assembly, type_def.extends()))
    };
    let enums: Vec<TypeId> = constructed.iter().filter(is_enum).map(|made| made.type_id).collect();
    if any_field_waits(module, sources, constructed) {
        finished.extend(fill_fields(module, sources, constructed, &enums));
    }
    let zeros = finished.into_iter().filter_map(|type_id| Some((type_id, zero_of(module, &enums, type_id)?)));
    let zeros: Vec<(TypeId, Value)> = zeros.collect();
    module.renew_array_defaults(&zeros);
}

/// Whether the type of a field can be a constructed structure, by the kinds of type that the signatures name. It spells no
/// name: a program with a constructed structure and no such field is a common one, and a class library has thousands of types.
fn any_field_waits(module: &Module, sources: &[DefinitionSource<'_>], constructed: &[Constructed]) -> bool {
    let waits = |assembly: &Assembly<'_>, row: u32, arguments: Option<&Arguments>| {
        let Some(type_def) = assembly.type_def(row) else {
            return false;
        };
        type_def.fields().filter_map(|field| field.signature()).any(|signature| match (&signature, arguments) {
            (SigType::Var(number), Some(Arguments::Written { world, types })) => {
                let argument = types.get(*number as usize);
                argument.is_some_and(|argument| is_constructed_structure(&sources[*world].assembly, argument))
            }
            (SigType::Var(number), Some(Arguments::Named(names))) => {
                matches!(names.get(*number as usize), Some(TypeArg::Instance { value_type: true, .. }))
            }
            _ => is_constructed_structure(assembly, &signature),
        })
    };
    constructed.iter().any(|made| waits(&sources[made.definition.0].assembly, made.definition.1, Some(&made.arguments)))
        || plain_types(module, sources).iter().any(|holder| waits(&sources[holder.of.at.0].assembly, holder.of.at.1, None))
}

/// Whether `signature` names a constructed structure that is no nullable type.
fn is_constructed_structure(assembly: &Assembly<'_>, signature: &SigType) -> bool {
    let SigType::GenericInst { definition, .. } = signature else {
        return false;
    };
    let SigType::ValueType(token) = **definition else {
        return false;
    };
    assembly.type_token_name(token).is_none_or(|name| (name.namespace, name.name) != ("System", "Nullable`1"))
}

/// Gives the fields their zeros, and answers the plain structures whose own zero has changed with that. `enums` are the
/// enums among the constructed types.
fn fill_fields(
    module: &mut Module,
    sources: &[DefinitionSource<'_>],
    constructed: &[Constructed],
    enums: &[TypeId],
) -> Vec<TypeId> {
    let assemblies: Vec<Assembly<'_>> = sources.iter().map(|source| source.assembly).collect();
    let program = Program::new(&assemblies).naming_each_assembly();
    let made: Vec<Holder> = constructed
        .iter()
        .filter_map(|made| {
            let arguments = made.arguments.named(&program)?;
            Some(Holder { type_id: made.type_id, of: TypeAt { at: made.definition, arguments } })
        })
        .collect();
    let plain = plain_types(module, sources);
    let named = |holder: &Holder| Some((program.structure_named(&holder.of)?, holder.type_id));
    let mut structures = BTreeMap::new();
    structures.extend(made.iter().filter(|holder| is_plainly_held(module, holder.type_id)).filter_map(named));
    let mut waiting: Vec<Waiting> = Vec::new();
    while !structures.is_empty() {
        let before = waiting.len();
        for holder in made.iter().chain(&plain) {
            waiting_fields(module, sources, &program, holder, holder.of.arguments.is_empty(), &structures, &mut waiting);
        }
        structures.clear();
        for holder in &plain {
            let holds = |field: &Waiting| field.holder == holder.type_id && matches!(field.place, Place::Instance(_));
            let is_new = waiting[before..].iter().any(holds) && !waiting[..before].iter().any(holds);
            if is_new && module.type_is_value_type(holder.type_id) {
                structures.extend(named(holder));
            }
        }
    }
    for _ in 0..=waiting.len() {
        let mut changed = false;
        for field in &waiting {
            if let (Place::Instance(slot), Some(zero)) = (field.place, zero_of(module, enums, field.structure)) {
                changed |= put(module, field.holder, slot, zero);
            }
        }
        if !changed {
            break;
        }
    }
    for field in &waiting {
        match (field.place, zero_of(module, enums, field.structure)) {
            (Place::Static(slot), Some(zero)) => module.set_static_default(slot, zero),
            (Place::Instance(slot), Some(zero)) if !module.type_is_value_type(field.holder) => {
                for heir in heirs_of(module, field.holder) {
                    put(module, heir, slot, zero.clone());
                }
            }
            _ => {}
        }
    }
    let has_one = |type_id: &TypeId| waiting.iter().any(|field| field.holder == *type_id);
    let plain = plain.iter().map(|holder| holder.type_id);
    plain.filter(|type_id| module.type_is_value_type(*type_id) && has_one(type_id)).collect()
}

/// Whether a field of the type `type_id` waits for a zero: a structure's that is no nullable type, and an enum's.
fn is_plainly_held(module: &Module, type_id: TypeId) -> bool {
    module.type_is_value_type(type_id) && module.nullable_underlying(type_id).is_none()
}

/// The types of the module that `sources` declare and that are no generic definition: no object is of one of those.
fn plain_types(module: &Module, sources: &[DefinitionSource<'_>]) -> Vec<Holder> {
    let mut found = Vec::new();
    for (position, source) in sources.iter().enumerate() {
        let generic = generic_definition_rows(&source.assembly);
        for (row, _) in (1u32..).zip(source.assembly.type_defs()).filter(|(row, _)| !generic.contains(row)) {
            let type_id = type_of(module, source, row);
            found.extend(type_id.map(|type_id| Holder { type_id, of: TypeAt { at: (position, row), arguments: Vec::new() } }));
        }
    }
    found
}

/// Adds the fields of `holder` whose type is one of `structures` to `waiting`.
fn waiting_fields(
    module: &Module,
    sources: &[DefinitionSource<'_>],
    program: &Program<'_>,
    holder: &Holder,
    is_plain: bool,
    structures: &BTreeMap<TypeArg, TypeId>,
    waiting: &mut Vec<Waiting>,
) {
    let source = &sources[holder.of.at.0];
    let Some(type_def) = source.assembly.type_def(holder.of.at.1) else {
        return;
    };
    let (mut own, mut own_static) = (0, 0);
    for field in type_def.fields().filter(|field| !field.is_literal()) {
        let counter = if field.is_static() { &mut own_static } else { &mut own };
        let index: usize = *counter;
        *counter += 1;
        let structure = structure_of(program, holder, &field, structures).and_then(|name| structures.get(&name).copied());
        let Some(structure) = structure else {
            continue;
        };
        let place = match (field.is_static(), is_plain) {
            (false, true) => module.field_slot(source.asm, field.token()).map(|slot| Place::Instance(slot as usize)),
            (true, true) => module.static_field_slot(source.asm, field.token()).map(Place::Static),
            (false, false) => {
                let count = type_def.fields().filter(|field| !field.is_static()).count();
                let slots = module.type_field_defaults(holder.type_id).map_or(0, |defaults| defaults.len());
                slots.checked_sub(count).map(|start| Place::Instance(start + index))
            }
            (true, false) => (0..module.static_field_count())
                .filter(|&slot| module.type_of_static_slot(slot) == Some(holder.type_id))
                .nth(index)
                .map(Place::Static),
        };
        waiting.extend(place.map(|place| Waiting { holder: holder.type_id, place, structure }));
    }
}

/// What `program` calls the type of `field`, a field of `holder`, where that can be one of `structures`.
fn structure_of(
    program: &Program<'_>,
    holder: &Holder,
    field: &Field<'_>,
    structures: &BTreeMap<TypeArg, TypeId>,
) -> Option<TypeArg> {
    let signature = field.signature()?;
    let can_be_one = match &signature {
        SigType::GenericInst { definition, .. } => matches!(**definition, SigType::ValueType(_)),
        SigType::ValueType(_) => structures.keys().any(|name| matches!(name, TypeArg::Named { .. })),
        SigType::Var(_) => true,
        _ => false,
    };
    if !can_be_one {
        return None;
    }
    program.type_named(holder.of.at.0, &signature)?.substitute(&holder.of.arguments, &[])
}

/// The zero of the structure `structure`, as far as the module has it, and of one of `enums` that of its one field, its number
/// (ECMA-335 6th ed II.14.3, Enums).
fn zero_of(module: &Module, enums: &[TypeId], structure: TypeId) -> Option<Value> {
    let fields = module.type_field_defaults(structure)?;
    if enums.contains(&structure) {
        return fields.into_iter().next();
    }
    Some(Value::Struct(fields.into_boxed_slice()))
}

/// Puts `zero` into the slot `slot` of new objects of `type_id`, and answers whether something else was there.
fn put(module: &mut Module, type_id: TypeId, slot: usize, zero: Value) -> bool {
    let Some(mut defaults) = module.type_field_defaults(type_id) else {
        return false;
    };
    match defaults.get_mut(slot) {
        Some(held) if *held != zero => *held = zero,
        _ => return false,
    }
    module.set_type_field_defaults(type_id, defaults);
    true
}

/// The classes below `class`. Each has the fields of `class` at the same slots.
fn heirs_of(module: &Module, class: TypeId) -> Vec<TypeId> {
    let count = module.type_count();
    let is_below = |&type_id: &TypeId| {
        core::iter::successors(module.type_base(type_id), |&base| module.type_base(base)).take(count).any(|base| base == class)
    };
    (0..count as TypeId).filter(is_below).collect()
}
