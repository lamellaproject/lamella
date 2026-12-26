//! The type, filter and inheritance flag select an ordered list of attribute factories.
//! Equal lists share code, while every call constructs fresh objects.

use super::*;
use factory::{Factories, allocate_array, integer, raise_exhaustion};

type Sequence = Vec<(Definition, usize)>;
pub(super) type Groups = BTreeMap<(Sequence, Sequence), BTreeSet<TypeHandle>>;

pub(super) fn append<'a>(
    resolver: &MetadataResolver<'a>,
    images: &Images<'a>,
    index: &Index<'a>,
    descriptors: &[TypeMeta],
    request: AttributeRequest,
    funcs: &mut Vec<Function>,
    names: &mut Vec<String>,
) -> Result<(), BuildError> {
    let AttributeRequest { type_class, presence, values } = request;
    let mut direct = BTreeMap::<TypeHandle, Sequence>::new();
    for (id, declaration) in index.declarations.iter().enumerate() {
        for &owner in &declaration.owners {
            direct
                .entry(owner)
                .or_default()
                .push((declaration.kind, id));
        }
    }
    let bases = base_classes(images, descriptors);
    let groups = group_owners(index, &direct, &bases).ok_or_else(|| {
        BuildError::UnmetDemand("cycle in the base classes of an attribute target".into())
    })?;
    let needed = index
        .members
        .as_ref()
        .map(|members| members.effects(presence, values))
        .unwrap_or_default();
    if !values && needed.is_empty() {
        funcs.push(is_defined(type_class, index, &groups, &BTreeMap::new()));
        names.push(IS_DEFINED.into());
        return Ok(());
    }
    let missing =
        || BuildError::UnmetDemand("cannot describe the custom attribute result array".into());
    let factories = Factories::new(images, resolver).ok_or_else(missing)?;
    let mut effects = BTreeMap::new();
    for id in needed {
        let d = &index.declarations[id];
        let function = factories
            .factory(d.image, d.kind, d.row, false)
            .ok_or_else(|| {
                BuildError::UnmetDemand(alloc::format!(
                    "cannot construct the inherited attribute with {:?} in image {}",
                    d.row.constructor,
                    d.image
                ))
            })?;
        let callee = funcs.len() as u32;
        names.push(alloc::format!("__lamella_attribute_effect_{callee}"));
        funcs.push(function);
        effects.insert(id, callee);
    }
    if presence {
        funcs.push(is_defined(type_class, index, &groups, &effects));
        names.push(IS_DEFINED.into());
    }
    if !values {
        return Ok(());
    }
    let mut shared = BTreeMap::new();
    let mut factories_by_id = Vec::new();
    for d in &index.declarations {
        let key = (d.image, d.row.constructor, d.row.value);
        let callee = match shared.entry(key) {
            alloc::collections::btree_map::Entry::Occupied(e) => *e.get(),
            alloc::collections::btree_map::Entry::Vacant(e) => {
                let function =
                    factories
                        .factory(d.image, d.kind, d.row, true)
                        .ok_or_else(|| {
                            BuildError::UnmetDemand(alloc::format!(
                                "cannot construct the custom attribute with {:?} in {}",
                                d.row.constructor,
                                images.images[d.image]
                                    .assembly_name()
                                    .unwrap_or("the input image")
                            ))
                        })?;
                let callee = funcs.len() as u32;
                names.push(alloc::format!("__lamella_attribute_factory_{callee}"));
                funcs.push(function);
                *e.insert(callee)
            }
        };
        factories_by_id.push(callee);
    }
    let allocator = funcs.len() as u32;
    funcs.push(result_array(images, &factories, index).ok_or_else(missing)?);
    names.push("__lamella_attribute_array".into());
    funcs.push(reader(
        type_class,
        index,
        groups,
        allocator,
        &factories_by_id,
        &effects,
    ));
    names.push(VALUES.into());
    Ok(())
}

fn base_classes(images: &Images<'_>, descriptors: &[TypeMeta]) -> BTreeMap<TypeHandle, TypeHandle> {
    let mut bases: BTreeMap<_, _> = descriptors
        .iter()
        .filter_map(|meta| Some((meta.handle, meta.base?)))
        .collect();
    // A library can derive from a constructed type that the program never
    // names. Follow the declaration for attributes even when the program
    // has no descriptor for that construction.
    for (image, source) in images.images.iter().enumerate() {
        for ty in source.type_defs() {
            let child = Definition {
                image,
                token: ty.token(),
            };
            let token = ty.extends();
            let parent = if token.table() == table::TYPE_SPEC {
                source
                    .type_spec_signature(token)
                    .and_then(|sig| images.generic_definition(image, &sig))
            } else {
                images.resolve(image, token)
            };
            if let Some(parent) = parent.and_then(Definition::handle)
                && let Some(handles) = images.handles(child)
            {
                for handle in handles {
                    bases.insert(handle, parent);
                }
            }
        }
    }
    bases
}

/// A nonmultiple application hides instances of its own concrete class on more
/// distant ancestors. Finish each level before adding its classes to the hidden set.
fn group_owners(
    index: &Index<'_>,
    direct: &BTreeMap<TypeHandle, Sequence>,
    bases: &BTreeMap<TypeHandle, TypeHandle>,
) -> Option<Groups> {
    let mut groups = Groups::new();
    let subjects: BTreeSet<_> = direct.keys().chain(bases.keys()).copied().collect();
    for subject in subjects {
        let own = direct.get(&subject).cloned().unwrap_or_default();
        let mut inherited = own.clone();
        let mut hidden: BTreeSet<_> = own.iter().map(|&(class, _)| class).collect();
        let mut seen = BTreeSet::from([subject]);
        let mut current = subject;
        while let Some(&parent) = bases.get(&current) {
            if !seen.insert(parent) {
                return None;
            }
            if let Some(entries) = direct.get(&parent) {
                for &(class, id) in entries {
                    let usage = &index.kinds.get(&class)?.usage;
                    if usage.inherited && (usage.multiple || !hidden.contains(&class)) {
                        inherited.push((class, id));
                    }
                }
                hidden.extend(entries.iter().map(|&(class, _)| class));
            }
            current = parent;
        }
        if !inherited.is_empty() {
            groups.entry((own, inherited)).or_default().insert(subject);
        }
    }
    Some(groups)
}

/// MemberInfo returns a vector of the requested reference type even if no
/// attribute matches. A value type cannot hold an attribute, so it gets object[].
fn result_array(
    images: &Images<'_>,
    factories: &Factories<'_, '_>,
    index: &Index<'_>,
) -> Option<Function> {
    // Include names used only as filters. A class without any applications can
    // still supply the element type of an empty result.
    let mut candidates = BTreeSet::new();
    let mut constructed = BTreeMap::new();
    let object = images.system("Object")?;
    let mut arrays = BTreeMap::<Definition, BTreeSet<TypeHandle>>::new();
    for (image, source) in images.images.iter().enumerate() {
        if image != images.core {
            for row in 1..=source.tables().row_count(table::TYPE_SPEC) {
                let token = Token::new(table::TYPE_SPEC, row);
                let Some(sig) = source.type_spec_signature(token) else {
                    continue;
                };
                let Some(handle) = images.closed_type(image, &sig) else {
                    continue;
                };
                if crate::generics::is_value_type_instantiation(&sig) {
                    arrays.entry(object).or_default().insert(handle);
                } else if let Some(array) = factories.constructed_array(image, token)
                    && array.element == Some(handle)
                {
                    constructed.insert(handle, array);
                }
            }
            candidates.extend(
                source
                    .type_refs()
                    .filter_map(|r| images.resolve(image, r.token())),
            );
            let generic = source.type_parameter_names();
            candidates.extend(
                source
                    .type_defs()
                    .filter(|t| !generic.contains_key(&t.token().row()))
                    .map(|t| Definition {
                        image,
                        token: t.token(),
                    }),
            );
        }
    }
    candidates.insert(object);
    let filters: BTreeSet<_> = index
        .kinds
        .values()
        .flat_map(|k| k.filters.iter().copied())
        .collect();
    let core = images.core;
    for ty in images.images[core].type_defs() {
        let def = Definition {
            image: core,
            token: ty.token(),
        };
        if filters.contains(&def.handle()?) {
            candidates.insert(def);
        }
    }
    for ty in candidates {
        let definition = images.images[ty.image].type_def(ty.token.row())?;
        if definition.name()?.name == "<Module>" {
            continue;
        }
        let element = if definition.is_value_type() {
            object
        } else {
            ty
        };
        arrays.entry(element).or_default().insert(ty.handle()?);
    }
    let (mut mb, args) = MirBuilder::new(&[MirType::I32, MirType::I32]);
    let exhausted = mb.block();
    let simple = arrays
        .into_iter()
        .map(|(element, filters)| (filters, factories.array(element)));
    let instances = constructed
        .into_iter()
        .map(|(handle, array)| (BTreeSet::from([handle]), Some(array)));
    for (filters, info) in simple.chain(instances) {
        let matched = mb.block();
        let next = mb.block();
        any_of(&mut mb, args[0], &filters, matched, next);
        mb.at(matched);
        let info = info?;
        let array = allocate_array(&mut mb, info, args[1], exhausted);
        mb.ret(array);
        mb.at(next);
    }
    mb.unreachable();
    mb.at(exhausted);
    raise_exhaustion(&mut mb);
    return_null(&mut mb);
    Some(mb.finish(Some(MirType::ObjectRef)))
}

fn return_null(mb: &mut MirBuilder) {
    let null = mb.emit(MirType::ObjectRef, cil::zero_inst(MirType::ObjectRef));
    mb.ret(null);
}

/// Both queries select the same declarations. Only the value reader needs
/// to construct the attributes it finds on a type.
pub(super) fn select_types(
    mb: &mut MirBuilder,
    groups: &Groups,
    subject: ValueId,
    inherit: ValueId,
    empty: usize,
) -> BTreeMap<Sequence, usize> {
    let mut sequences = BTreeMap::from([(Vec::new(), empty)]);
    for ((direct, inherited), owners) in groups {
        let own = *sequences
            .entry(direct.clone())
            .or_insert_with(|| mb.block());
        let all = *sequences
            .entry(inherited.clone())
            .or_insert_with(|| mb.block());
        let select = if own == all { own } else { mb.block() };
        let next = mb.block();
        any_of(mb, subject, owners, select, next);
        if own != all {
            mb.at(select);
            mb.branch(inherit, all, own);
        }
        mb.at(next);
    }
    mb.jump(empty, Vec::new());
    sequences.remove(&Vec::new());
    sequences
}

fn reader(
    type_class: TypeHandle,
    index: &Index<'_>,
    groups: Groups,
    allocator: u32,
    factories: &[u32],
    effects: &BTreeMap<usize, u32>,
) -> Function {
    let (mut mb, args) = MirBuilder::new(QUERY);
    let trap = mb.block();
    let failed = mb.block();
    let empty = mb.block();
    let mut outputs = BTreeMap::<Vec<(u32, bool)>, usize>::new();
    outputs.insert(Vec::new(), empty);
    let (subject, filter) = checked_query(
        &mut mb,
        type_class,
        &args,
        trap,
        index,
        empty,
        |mb, answer| {
            let calls = answer
                .calls
                .iter()
                .map(|call| {
                    let callee = if call.store {
                        factories[call.id]
                    } else {
                        effects[&call.id]
                    };
                    (callee, call.store)
                })
                .collect();
            *outputs.entry(calls).or_insert_with(|| mb.block())
        },
    );
    for (sequence, start) in select_types(&mut mb, &groups, subject, args[2], empty) {
        mb.at(start);
        let mut results = BTreeMap::<TypeHandle, Vec<(u32, bool)>>::new();
        for (kind, id) in sequence {
            for filter in &index.kinds[&kind].filters {
                results
                    .entry(*filter)
                    .or_default()
                    .push((factories[id], true));
            }
        }
        let mut choices = BTreeMap::<usize, BTreeSet<TypeHandle>>::new();
        for (handle, calls) in results {
            let block = *outputs.entry(calls).or_insert_with(|| mb.block());
            choices.entry(block).or_default().insert(handle);
        }
        for (block, handles) in choices {
            let next = mb.block();
            any_of(&mut mb, filter, &handles, block, next);
            mb.at(next);
        }
        mb.jump(empty, Vec::new());
    }
    for (calls, block) in outputs {
        mb.at(block);
        let length = calls.iter().filter(|(_, store)| *store).count();
        let count = integer(&mut mb, length as u32);
        let array = mb.emit(
            MirType::ObjectRef,
            Inst::Call {
                callee: allocator,
                args: vec![filter, count],
            },
        );
        if !calls.is_empty() {
            let ready = mb.block();
            let nonnull = mb.emit(
                MirType::I32,
                Inst::Convert {
                    value: array,
                    kind: ConvKind::RefToInt,
                },
            );
            mb.branch(nonnull, ready, failed);
            mb.at(ready);
        }
        let mut i = 0;
        for (callee, store) in calls {
            let args = if store {
                let position = integer(&mut mb, i);
                i += 1;
                vec![array, position]
            } else {
                Vec::new()
            };
            mb.call_preserving_exception(Inst::Call { callee, args }, failed);
        }
        mb.ret(array);
    }
    mb.at(failed);
    return_null(&mut mb);
    mb.at(trap);
    mb.unreachable();
    mb.finish(Some(MirType::ObjectRef))
}

