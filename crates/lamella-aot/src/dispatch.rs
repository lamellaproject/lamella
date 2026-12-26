//! The dispatch records an emitted object carries, read off the MIR it lowers: which table entries
//! each function dispatches through, and each laid descriptor's immediate base. The format, and why
//! a link wants them, are [`lamella_elf::dispatch`]'s.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use lamella_elf::dispatch::{
    DISPATCH_RECORDS, DispatchSlot, EXCEPTION_RECORDS, dispatch_record_name, dynamic_alloc_record_name,
    exception_escape_record_name, exception_type_record_name, finalizer_record_name,
    hierarchy_record_name,
};
use lamella_ir::{CmpOp, Function, Inst, MirType, StaticOwner, Terminator, TypeHandle, ValueId};
use lamella_metadata::tables::table;
use lamella_token::Token;

use crate::resolver::{
    DescQualifiers, MetadataResolver, TypeMeta, VtableEntry, decodable_signature, descriptor_symbol,
    method_symbol, reference_handle_parts, symbol_type_name,
};

/// Use the slot identified during method resolution. A caller can allocate
/// a library type without having a descriptor for every base in its chain.
fn finalizers<'a>(descriptors: &'a [TypeMeta], names: &[&'a str]) -> BTreeMap<TypeHandle, &'a str> {
    descriptors
        .iter()
        .filter_map(|meta| {
            let method = match meta.vtable.get(meta.finalizer_slot?)? {
                VtableEntry::Func(index) => *names.get(*index as usize)?,
                VtableEntry::Extern(name) => name.as_str(),
                VtableEntry::Membership => return None,
            };
            Some((meta.handle, method))
        })
        .collect()
}

/// A constructor can expose its receiver even when its caller only throws
/// the object. Check the receiver in the body that initializes it, including
/// a base constructor in a different assembly.
#[derive(Default)]
struct Exceptions {
    non_exceptions: BTreeSet<TypeHandle>,
    constructors: BTreeSet<u32>,
    imports: BTreeSet<String>,
}

impl Exceptions {
    fn collect(
        resolver: &MetadataResolver<'_>,
        descriptors: &[TypeMeta],
        qualifiers: &DescQualifiers,
        records: &mut BTreeSet<String>,
    ) -> Self {
        let mut result = Self::default();
        // The initializer's private failure record has no class. Every
        // other allocation with a missing descriptor may be an exception.
        result.non_exceptions.insert(TypeHandle(Token::new(table::TYPE_DEF, 0).0));
        let mut objects = BTreeSet::new();
        let mut roots = BTreeSet::new();
        let mut bases = BTreeMap::new();
        for d in descriptors {
            bases.insert(d.handle, d.base);
            let set = match d.full_name.as_deref() {
                Some("System.Exception") => &mut roots,
                Some("System.Object") => &mut objects,
                _ => continue,
            };
            let owner = match reference_handle_parts(d.handle) {
                Some((ordinal, _)) => resolver.references().get(ordinal).copied(),
                None => Some(resolver.assembly()),
            };
            if owner.is_some_and(|assembly| assembly.is_core_library()) {
                set.insert(d.handle);
            }
        }
        for d in descriptors {
            // Only a complete path to System.Exception permits dropping
            // methods. Count a possible escape even on a partial path,
            // since another object may supply the missing base.
            let mut current = d.handle;
            for _ in 0..bases.len() {
                if roots.contains(&current) || objects.contains(&current) {
                    break;
                }
                let Some(&Some(base)) = bases.get(&current) else { break };
                current = base;
            }
            if roots.contains(&current)
                && let Some(symbol) = named_descriptor(d.handle, qualifiers)
            {
                records.insert(exception_type_record_name(&symbol));
            }
            if objects.contains(&current) {
                result.non_exceptions.insert(d.handle);
            }
        }
        for ty in resolver.assembly().type_defs() {
            let handle = TypeHandle(ty.token().0);
            if !result.non_exceptions.contains(&handle) || objects.contains(&handle) {
                result.constructors.extend(ty.methods()
                    .filter(|m| !m.is_static() && m.name() == Some(".ctor"))
                    .map(|m| m.rid()));
            }
        }
        for body in resolver.monomorphized().bodies() {
            if &*body.name == ".ctor"
                && !result.non_exceptions.contains(&crate::generics::instantiation_handle(&body.instantiation))
            {
                result.constructors.insert(body.index);
            }
        }
        for &handle in bases.keys() {
            if result.non_exceptions.contains(&handle) && !objects.contains(&handle) {
                continue;
            }
            let Some((ordinal, token)) = reference_handle_parts(handle) else { continue };
            let Some(&owner) = resolver.references().get(ordinal) else { continue };
            let Some(ty) = owner.type_def(Token(token).row()) else { continue };
            let declaring = symbol_type_name(owner, ty.token());
            for ctor in ty.methods().filter(|m| !m.is_static() && m.name() == Some(".ctor")) {
                if let Some(sig) = decodable_signature(&ctor) {
                    result.imports.insert(method_symbol(
                        &declaring, owner, ".ctor", &sig.parameters, &sig.return_type,
                    ));
                }
            }
        }
        result
    }

    fn escapes(&self, index: u32, func: &Function) -> bool {
        let mut values = BTreeSet::new();
        if self.constructors.contains(&index)
            && let Some(receiver) = func.blocks.get(func.entry.0 as usize).and_then(|b| b.params.first())
        {
            values.insert(*receiver);
        }
        let mut nulls = BTreeSet::new();
        for (id, inst) in func.blocks.iter().flat_map(|b| &b.insts) {
            match inst {
                Inst::Alloc { handle, .. } if !self.non_exceptions.contains(handle) => {
                    values.insert(*id);
                }
                Inst::AllocDescribed { .. } => return true,
                Inst::ConstInt { ty: MirType::ObjectRef, value: 0 } => {
                    nulls.insert(*id);
                }
                _ => {}
            }
        }
        if values.is_empty() {
            return false;
        }
        let used = |args: &[ValueId]| args.iter().any(|v| values.contains(v));
        func.blocks.iter().any(|block| {
            let escapes = block.insts.iter().any(|(_, inst)| match inst {
                // Check the stored value and every argument after the
                // receiver, even when they name the receiver itself.
                Inst::FieldStore { value, .. } => values.contains(value),
                Inst::Call { callee, args } if self.constructors.contains(callee) => {
                    used(args.get(1..).unwrap_or_default())
                }
                Inst::PInvoke { import, args } if self.imports.contains(&**import) => {
                    used(args.get(1..).unwrap_or_default())
                }
                Inst::LoadTypeDesc { .. } => false,
                Inst::Compare { op: CmpOp::Eq, rhs, .. } if nulls.contains(rhs) => false,
                Inst::StaticStore {
                    owner: StaticOwner::Own,
                    offset: crate::cil::G_EXCEPTION_MESSAGE_OFFSET,
                    ..
                } => false,
                _ => {
                    let mut found = false;
                    crate::regalloc::each_inst_use(inst, |v| found |= values.contains(&v));
                    found
                }
            });
            escapes || match &block.terminator {
                Some(Terminator::Jump { args, .. }) => used(args),
                Some(Terminator::Branch { cond, true_args, false_args, .. }) => {
                    values.contains(cond) || used(true_args) || used(false_args)
                }
                Some(Terminator::Return(Some(v))) => values.contains(v),
                Some(Terminator::Return(None) | Terminator::Allocation { .. }
                    | Terminator::Unreachable) | None => false,
            }
        })
    }
}

/// Every record name for an object of `funcs`, each named by the entry of `names` at its index, that
/// lays `descriptors`. Every object declares its exception format and its support for dispatch
/// records. Each function records the slots it calls and the finalizable types it allocates.
/// Each descriptor records its known base. Sorting the names and removing duplicates makes the result
/// independent of the order in which the backend lowers the functions.
///
/// **A DESCRIPTOR RECORDS THE END OF ITS CHAIN ONLY WHEN ITS TYPE HAS NO BASE**, which among classes
/// is `System.Object` alone. A descriptor's `base` is also `None` when the base cannot be named here
/// -- a base outside the plan, or one that no attached reference declares -- and recording that as an
/// end would tell the link the type derives from nothing, so a call declared on `object` would not
/// keep this type's override. Such a descriptor records nothing: another copy may name its base,
/// and if none does, the link keeps all of its slots.
pub(crate) fn record_names(
    funcs: &[Function],
    names: &[&str],
    descriptors: &[TypeMeta],
    qualifiers: &DescQualifiers,
    resolver: Option<&MetadataResolver<'_>>,
) -> Vec<String> {
    let mut records = BTreeSet::new();
    let finalizers = finalizers(descriptors, names);
    records.insert(String::from(DISPATCH_RECORDS));
    records.insert(String::from(lamella_elf::EH_OBJECT_RECORD));
    // Raw MIR inputs lack the metadata that identifies constructors.
    // Without the marker the link keeps the ordinary dispatch rules.
    let exceptions = resolver.map(|resolver| {
        records.insert(String::from(EXCEPTION_RECORDS));
        Exceptions::collect(resolver, descriptors, qualifiers, &mut records)
    });
    for descriptor in descriptors {
        let Some(symbol) = named_descriptor(descriptor.handle, qualifiers) else {
            continue;
        };
        match descriptor.base {
            Some(base) => {
                if let Some(base) = named_descriptor(base, qualifiers) {
                    records.insert(hierarchy_record_name(&symbol, Some(&base)));
                }
            }
            None if descriptor.full_name.as_deref() == Some("System.Object") => {
                records.insert(hierarchy_record_name(&symbol, None));
            }
            None => {}
        }
    }
    for (index, (func, name)) in funcs.iter().zip(names).enumerate() {
        if let Some(exceptions) = &exceptions
            && (*name == crate::cil::CAUGHT_EXCEPTION || exceptions.escapes(index as u32, func))
        {
            records.insert(exception_escape_record_name(name));
        }
        for (_, inst) in func.blocks.iter().flat_map(|block| &block.insts) {
            let slot = match inst {
                Inst::Alloc { handle, .. } => {
                    if let Some(method) = finalizers.get(handle)
                        && let Some(descriptor) = named_descriptor(*handle, qualifiers)
                    {
                        records.insert(finalizer_record_name(&descriptor, method, name));
                        if exceptions.as_ref().is_some_and(|e| !e.non_exceptions.contains(handle)) {
                            records.insert(exception_escape_record_name(name));
                        }
                    }
                    continue;
                }
                Inst::AllocDescribed { .. } => {
                    records.insert(dynamic_alloc_record_name(name));
                    continue;
                }
                Inst::CallVirtual {
                    slot,
                    declaring_type,
                    ..
                }
                | Inst::VirtualFuncAddr {
                    slot,
                    declaring_type,
                    ..
                } => match declaring_type.and_then(|handle| named_descriptor(handle, qualifiers)) {
                    Some(declaring) => DispatchSlot::Virtual {
                        slot: *slot,
                        declaring,
                    },
                    None => DispatchSlot::AnyVirtual(*slot),
                },
                Inst::CallInterface { tag, .. } | Inst::InterfaceFuncAddr { tag, .. } => {
                    DispatchSlot::Interface(*tag)
                }
                _ => continue,
            };
            records.insert(dispatch_record_name(&slot, name));
        }
    }
    records.into_iter().collect()
}

/// The symbol a record name is written as: local, of size zero, at the start of the text, and the
/// target of no relocation.
pub(crate) fn record_symbol(name: &str) -> lamella_elf::Symbol<'_> {
    lamella_elf::Symbol {
        name,
        value: 0,
        size: 0,
        binding: lamella_elf::Binding::Local,
        kind: lamella_elf::SymbolType::NoType,
        section: lamella_elf::SymbolSection::Text,
    }
}

/// The descriptor symbol `handle` is laid under, or `None` for a reference handle this object has
/// no qualifier for -- a record that cannot name a descriptor names none, rather than a wrong one.
fn named_descriptor(handle: TypeHandle, qualifiers: &DescQualifiers) -> Option<String> {
    if let Some((ordinal, _)) = reference_handle_parts(handle)
        && ordinal >= qualifiers.references.len()
    {
        return None;
    }
    Some(descriptor_symbol(handle.0, qualifiers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use lamella_elf::dispatch::{dispatch_record, hierarchy_record};
    use lamella_ir::{BasicBlock, BlockId, MirType, Terminator, ValueId};

    /// A program build's qualifiers: its own descriptors under `own`, the corlib's under `corlib`.
    fn qualifiers() -> DescQualifiers {
        DescQualifiers {
            own: Some(String::from("own00001")),
            references: vec![String::from("corlib01")],
            string: None,
            type_object_class: None,
        }
    }

    /// A descriptor with no tables, named `full_name`, deriving from `base`.
    fn descriptor(handle: u32, base: Option<u32>, full_name: &str) -> TypeMeta {
        TypeMeta {
            handle: TypeHandle(handle),
            type_tag: 0,
            vtable: vec![],
            itable: vec![],
            base: base.map(TypeHandle),
            words: None,
            pointee: None,
            reflection_kind: 0,
            exported: true,
            finalizer_slot: None,
            laid_by_owner: false,
            full_name: Some(full_name.into()),
        }
    }

    /// One function of the instructions `insts`, its receiver the one parameter.
    fn function(insts: Vec<Inst>) -> Function {
        let insts: Vec<(ValueId, Inst)> = insts
            .into_iter()
            .enumerate()
            .map(|(i, inst)| (ValueId(i as u32 + 1), inst))
            .collect();
        let count = insts.len();
        Function {
            params: vec![MirType::ObjectRef],
            ret: None,
            value_types: core::iter::once(MirType::ObjectRef)
                .chain((0..count).map(|_| MirType::I32))
                .collect(),
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts,
                terminator: Some(Terminator::Return(None)),
            }],
        }
    }

    /// The reference handle the corlib's TypeDef row `row` is named by in a program build.
    fn corlib_type(row: u32) -> TypeHandle {
        crate::resolver::reference_handle(0, 0x0200_0000 | row)
    }

    #[test]
    fn a_constructor_can_expose_its_receiver_as_a_value() {
        let mut exceptions = Exceptions::default();
        exceptions.constructors.extend([1, 2]);
        exceptions.imports.insert("Base..ctor".into());
        let this = ValueId(0);
        let other = ValueId(1);
        let escapes = |value| {
            [
                Inst::FieldStore { base: this, offset: 0, value },
                Inst::Call { callee: 2, args: vec![this, value] },
                Inst::PInvoke { import: "Base..ctor".into(), args: vec![this, value] },
            ]
            .map(|inst| {
                let mut body = function(vec![
                    Inst::ConstInt { ty: MirType::ObjectRef, value: 0 },
                    inst,
                ]);
                body.value_types[1] = MirType::ObjectRef;
                exceptions.escapes(1, &body)
            })
        };
        assert_eq!(escapes(other), [false; 3]);
        assert_eq!(escapes(this), [true; 3]);
    }

    #[test]
    fn a_returned_allocation_without_a_known_base_may_be_an_exception() {
        let handle = corlib_type(1);
        let mut body = function(vec![Inst::Alloc {
            handle,
            payload_size: 4,
            ref_offsets: vec![].into_boxed_slice(),
        }]);
        body.ret = Some(MirType::ObjectRef);
        body.value_types[1] = MirType::ObjectRef;
        body.blocks[0].terminator = Some(Terminator::Return(Some(ValueId(1))));
        let mut exceptions = Exceptions::default();
        assert!(exceptions.escapes(0, &body));
        exceptions.non_exceptions.insert(handle);
        assert!(!exceptions.escapes(0, &body));
    }

    #[test]
    fn a_clone_needs_the_finalizer_of_its_runtime_type() {
        let clone = function(vec![Inst::AllocDescribed {
            descriptor: ValueId(1),
            payload_size: ValueId(2),
        }]);
        let records = record_names(&[clone], &["clone"], &[], &DescQualifiers::default(), None);
        assert!(!records.iter().any(|r| r == EXCEPTION_RECORDS));
        assert!(records.iter().any(|r| r == "__lamella_dynamic_alloc_clone"));
    }

    #[test]
    fn each_dispatch_records_its_slot_or_tag_and_the_type_that_declares_it() {
        let object_type = corlib_type(1);
        let funcs = vec![function(vec![
            Inst::CallVirtual {
                slot: 0,
                declaring_type: Some(object_type),
                args: vec![ValueId(0)],
                returns_value: false,
            },
            Inst::VirtualFuncAddr {
                object: ValueId(0),
                slot: 2,
                declaring_type: Some(TypeHandle(0x0200_0003)),
            },
            Inst::CallVirtual {
                slot: 5,
                declaring_type: None,
                args: vec![ValueId(0)],
                returns_value: false,
            },
            Inst::CallInterface {
                tag: 0xBEEF,
                args: vec![ValueId(0)],
                returns_value: false,
            },
            Inst::InterfaceFuncAddr {
                object: ValueId(0),
                tag: 0xCAFE,
            },
        ])];
        let records = record_names(&funcs, &["Main"], &[], &qualifiers(), None);
        let mut dispatches: Vec<(DispatchSlot, &str)> = records
            .iter()
            .filter_map(|name| dispatch_record(name))
            .collect();
        dispatches.sort();
        let object_symbol = descriptor_symbol(object_type.0, &qualifiers());
        let own_symbol = descriptor_symbol(0x0200_0003, &qualifiers());
        assert_eq!(
            dispatches,
            [
                (
                    DispatchSlot::Virtual {
                        slot: 0,
                        declaring: object_symbol
                    },
                    "Main"
                ),
                (
                    DispatchSlot::Virtual {
                        slot: 2,
                        declaring: own_symbol
                    },
                    "Main"
                ),
                (DispatchSlot::AnyVirtual(5), "Main"),
                (DispatchSlot::Interface(0xBEEF), "Main"),
                (DispatchSlot::Interface(0xCAFE), "Main"),
            ]
        );
        assert!(
            records.iter().any(|name| name == DISPATCH_RECORDS),
            "the object marks that it records its dispatches"
        );
    }

    /// A descriptor records the end of its chain only as `System.Object`: any other descriptor
    /// with no base named here is a type whose base this build could not name, and recording an
    /// end for it would tell the link it derives from nothing.
    #[test]
    fn only_system_object_records_the_end_of_its_chain() {
        let object_type = corlib_type(1);
        let descriptors = vec![
            descriptor(0x0200_0002, Some(object_type.0), "Shapes.Shape"),
            descriptor(object_type.0, None, "System.Object"),
            descriptor(0x0200_0004, None, "Shapes.Elsewhere"),
        ];
        let records = record_names(&[], &[], &descriptors, &qualifiers(), None);
        let mut chains: Vec<(String, Option<String>)> = records
            .iter()
            .filter_map(|name| hierarchy_record(name))
            .map(|(d, base)| (String::from(d), base.map(String::from)))
            .collect();
        chains.sort();
        let symbol = |handle: u32| descriptor_symbol(handle, &qualifiers());
        let mut expected = vec![
            (symbol(0x0200_0002), Some(symbol(object_type.0))),
            (symbol(object_type.0), None),
        ];
        expected.sort();
        assert_eq!(
            chains, expected,
            "`Shapes.Elsewhere` has no base named here and records nothing"
        );
    }

    /// A record never names a descriptor this object has no qualifier for: the call falls back to
    /// the slot alone, which keeps the slot everywhere, rather than naming a different type.
    #[test]
    fn a_declaring_type_with_no_qualifier_records_the_slot_alone() {
        let unqualified = crate::resolver::reference_handle(3, 0x0200_0001);
        let funcs = vec![function(vec![Inst::CallVirtual {
            slot: 1,
            declaring_type: Some(unqualified),
            args: vec![ValueId(0)],
            returns_value: false,
        }])];
        let records = record_names(&funcs, &["Main"], &[], &qualifiers(), None);
        assert!(
            records
                .iter()
                .any(|name| dispatch_record(name) == Some((DispatchSlot::AnyVirtual(1), "Main"))),
            "got {records:?}"
        );
    }
}
