//! Selection of the inherited comparison and hash for a boxed structure.

use super::{
    BTreeMap, BTreeSet, Constructed, Declared, DefinitionSource, MEMBER_REF, Module, Token, TypeId, Vec, key_of,
};
use core::cell::OnceCell;
use lamella_cil_runtime::{Value, module::FieldStorage};
use lamella_generics::{Program, TypeArg, TypeAt};
use lamella_metadata::SigType;
use lamella_metadata::signature::{element, payload_free_sig};

/// A reference can supply its own equality and hash. A structure can contain such a field
/// or override either method itself. The latter is how Decimal compares values across scales.
/// The choice belongs to the type, so a lookup with a numeric key pays no test for it.
pub(super) fn bind(
    module: &mut Module,
    sources: &[DefinitionSource<'_>],
    declared: &BTreeMap<TypeId, Declared>,
    constructed: &[Constructed],
    missing: &mut BTreeSet<u32>,
) {
    let Some((position, core)) = sources
        .iter()
        .enumerate()
        .find(|(_, source)| source.assembly.is_core_library())
    else {
        return;
    };
    let Some(base) = core.assembly.find_type("System", "ValueType") else {
        return;
    };
    let named = |name: &str| base.methods().find(|method| method.name() == Some(name));
    if named("FieldAt").is_none() {
        return;
    }
    nested_storage(module, sources, declared, constructed);
    let texts = text_fields(module, sources, declared, constructed);
    let base_refs = base_references(sources, core.asm);
    for (name, walk) in [("Equals", "EqualsFields"), ("GetHashCode", "HashFields")] {
        let (Some(method), Some(helper)) = (named(name), named(walk)) else {
            continue;
        };
        let Some(fast) = module.resolve(core.asm, method.token()) else {
            continue;
        };
        let Some(key) = key_of(sources, (position, method.rid())) else {
            continue;
        };
        let signature = module.intern_sig(&key);
        let slot = module.method_slot(fast);
        let target = |module: &Module, id| {
            slot.and_then(|slot| module.vtable_entry(id, slot))
                .or_else(|| module.sig_dispatch(id, signature))
        };
        let inherits = |module: &Module, id| target(module, id).is_none_or(|method| method == fast);
        let direct: Vec<_> = base_refs
            .iter()
            .copied()
            .filter(|&(asm, token)| module.resolve(asm, token) == Some(fast))
            .collect();
        let receivers = declared.keys().copied().filter(|&id| module.type_is_value_type(id));
        let inherited = receivers.clone().filter(|&id| inherits(module, id));
        let managed = requiring_dispatch(module, inherited, &texts, |id| !inherits(module, id));
        if managed.is_empty() && direct.is_empty() {
            continue;
        }
        if core.type_offset.is_none() {
            if direct.is_empty() {
                scalar_methods(module, core, managed.iter().copied(), name, missing);
            } else {
                scalar_methods(module, core, receivers, name, missing);
            }
        }
        let Some(body) = module.resolve(core.asm, helper.token()) else {
            // A library loaded on demand brings in the field walk and its callees on the next pass.
            if core.type_offset.is_none() {
                missing.insert(helper.rid());
            }
            continue;
        };
        // A direct base call bypasses the virtual table. The same reference can also
        // occur in a virtual call, which still needs the slot of the public method.
        if !direct.is_empty() {
            if let Some(slot) = slot {
                module.bind_method_slot(body, slot);
            }
            for (asm, token) in direct {
                module.bind_token(asm, token, body);
            }
        }
        for id in managed {
            if let Some(slot) = slot {
                module.set_vtable_entry(id, slot, body);
            }
            module.add_sig_method(id, &key, body);
        }
    }
}

/// References that can name the inherited method directly inside a structure's own override.
fn base_references(sources: &[DefinitionSource<'_>], core: u8) -> Vec<(u8, Token)> {
    let mut refs = Vec::new();
    for source in sources.iter().filter(|source| source.asm != core) {
        for (index, member) in source.assembly.member_refs().enumerate() {
            if !matches!(member.name(), Some("Equals" | "GetHashCode")) {
                continue;
            }
            let parent = source.assembly.type_token_name(member.parent());
            if parent.is_some_and(|ty| ty.namespace == "System" && ty.name == "ValueType") {
                refs.push((source.asm, Token::new(MEMBER_REF, index as u32 + 1)));
            }
        }
    }
    refs
}

/// A scalar in a mixed structure can be boxed by the walk without any box instruction
/// naming its type. A library loaded on demand needs the override on that box as well.
fn scalar_methods(
    module: &Module,
    core: &DefinitionSource<'_>,
    managed: impl Iterator<Item = TypeId>,
    method: &str,
    missing: &mut BTreeSet<u32>,
) {
    let mut types = Vec::new();
    for id in managed {
        let Some(fields) = module.type_field_defaults(id) else {
            continue;
        };
        for (slot, value) in fields.iter().enumerate() {
            if matches!(module.type_field_storage(id, slot), Some(FieldStorage::ValueType(_))) {
                continue;
            }
            types.push(match value {
                Value::Int32(_) => "Int32",
                Value::Int64(_) => "Int64",
                Value::NativeInt(_) => "IntPtr",
                #[cfg(feature = "float")]
                Value::Float(_) => "Double",
                #[cfg(feature = "float")]
                Value::Single(_) => "Single",
                _ => continue,
            });
        }
    }
    for name in types {
        let Some(def) = core.assembly.find_type("System", name) else {
            continue;
        };
        let body = def.methods().find(|m| m.is_virtual() && m.name() == Some(method));
        if let Some(body) = body.filter(|m| module.resolve(core.asm, m.token()).is_none()) {
            missing.insert(body.rid());
        }
    }
}

/// The byte layout can be absent for a constructed type or for a field of one. Boxing
/// the field still needs the identity of the structure that the slot holds.
fn nested_storage(
    module: &mut Module,
    sources: &[DefinitionSource<'_>],
    declared: &BTreeMap<TypeId, Declared>,
    constructed: &[Constructed],
) {
    let needs = |id| {
        module.type_is_value_type(id)
            && module.type_field_storage(id, 0).is_none()
            && module.type_field_defaults(id).is_some_and(|fields| {
                fields
                    .iter()
                    .any(|field| matches!(field, Value::Null | Value::Struct(_)))
            })
    };
    let waiting: Vec<_> = declared.keys().copied().filter(|&id| needs(id)).collect();
    if waiting.is_empty() {
        return;
    }
    let assemblies: Vec<_> = sources.iter().map(|source| source.assembly).collect();
    let program = Program::new(&assemblies).naming_each_assembly();
    let owner = |d: &Declared| {
        let arguments = match d.made {
            Some(index) => constructed[index].arguments.named(&program)?,
            None => Vec::new(),
        };
        Some(TypeAt { at: d.at, arguments })
    };
    // A list and not a map, whose code for keys of this kind a board's firmware would hold for this alone.
    let mut structures = Vec::new();
    for (&id, d) in declared.iter().filter(|&(&id, _)| module.type_is_value_type(id)) {
        if let Some(name) = owner(d).and_then(|of| program.structure_named(&of)) {
            structures.push((name, id));
        }
    }
    for id in waiting {
        let Some(of) = owner(&declared[&id]) else { continue };
        let Some(def) = assemblies[of.at.0].type_def(of.at.1) else {
            continue;
        };
        let fields = def.fields().filter(|f| !f.is_static()).map(|field| {
            let ty = program
                .type_named(of.at.0, &field.signature()?)?
                .substitute(&of.arguments, &[])?;
            match ty {
                TypeArg::Named { value_type: true, .. } | TypeArg::Instance { value_type: true, .. } => {
                    structures.iter().find(|(name, _)| *name == ty).map(|&(_, id)| FieldStorage::ValueType(id))
                }
                TypeArg::Primitive(code) => super::super::field_storage(&payload_free_sig(code)?, &|_| None),
                TypeArg::Pointer(_) => Some(FieldStorage::Native),
                _ => Some(FieldStorage::Reference),
            }
        });
        if let Some(fields) = fields.collect::<Option<Vec<_>>>() {
            module.set_type_field_storage(id, &fields);
        }
    }
}

/// The fields that a structure declares as strings, each with its slot. Nothing overrides a string's comparison or hash,
/// so the runtime's own walk reads its characters, and a key with a name in it stays as fast as one of numbers.
fn text_fields(
    module: &Module,
    sources: &[DefinitionSource<'_>],
    declared: &BTreeMap<TypeId, Declared>,
    constructed: &[Constructed],
) -> Vec<(TypeId, usize)> {
    // Only a constructed structure asks for these. A prompt's session has an assembly for each line.
    let (assemblies, program) = (OnceCell::new(), OnceCell::new());
    let all = || assemblies.get_or_init(|| sources.iter().map(|source| source.assembly).collect::<Vec<_>>());
    let mut texts = Vec::new();
    let refers = |id| module.type_field_defaults(id).is_some_and(|fields| fields.contains(&Value::Null));
    for (&id, of) in declared.iter().filter(|&(&id, _)| module.type_is_value_type(id) && refers(id)) {
        let Some(definition) = sources[of.at.0].assembly.type_def(of.at.1) else { continue };
        for (slot, field) in definition.fields().filter(|field| !field.is_static()).enumerate() {
            let is_text = match field.signature() {
                Some(SigType::String) => true,
                Some(SigType::Var(index)) => of
                    .made
                    .and_then(|made| constructed[made].arguments.named(program.get_or_init(|| Program::new(all()))))
                    .is_some_and(|arguments| arguments.get(index as usize) == Some(&TypeArg::Primitive(element::STRING))),
                _ => false,
            };
            if is_text {
                texts.push((id, slot));
            }
        }
    }
    texts
}

/// An enclosing structure needs the managed walk as soon as one of its fields does.
fn requiring_dispatch(
    module: &Module,
    receivers: impl Iterator<Item = TypeId>,
    texts: &[(TypeId, usize)],
    overrides: impl Fn(TypeId) -> bool,
) -> BTreeSet<TypeId> {
    let mut managed = BTreeSet::new();
    let mut nested = Vec::new();
    for id in receivers {
        let Some(fields) = module.type_field_defaults(id) else {
            continue;
        };
        for (index, field) in fields.iter().enumerate() {
            if !matches!(field, Value::Null | Value::Struct(_)) || texts.contains(&(id, index)) {
                continue;
            }
            match module.type_field_storage(id, index) {
                Some(FieldStorage::ValueType(inner))
                    if !overrides(inner) && module.nullable_underlying(inner).is_none() =>
                {
                    nested.push((id, inner));
                }
                _ => {
                    managed.insert(id);
                    break;
                }
            }
        }
    }
    loop {
        let before = managed.len();
        for &(outer, inner) in &nested {
            if managed.contains(&inner) {
                managed.insert(outer);
            }
        }
        if before == managed.len() {
            return managed;
        }
    }
}
