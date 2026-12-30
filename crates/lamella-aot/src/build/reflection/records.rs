//! Type descriptors carry their member records. The program supplies the directories for lookup.

use super::*;
use lamella_elf::{Binding, Relocation, Symbol, SymbolSection, SymbolType};

#[derive(Default)]
pub(crate) struct Records {
    pub(crate) handles: BTreeSet<TypeHandle>,
    pub(super) arrays: BTreeMap<TypeHandle, ArrayType>,
    pub(super) name: &'static str,
    groups: BTreeMap<TypeHandle, Group>,
    images: Option<ImageDirectory>,
}

/// Type identity does not require a storage layout. A parameter can
/// describe an open array without ever being used in an allocation.
pub(super) struct ArrayType {
    pub(super) rank: u32,
    pub(super) element: TypeHandle,
    pub(super) layout: Option<(u32, u32)>,
}

struct ImageDirectory {
    name: &'static str,
    records: Group,
    types: Vec<(u32, TypeHandle)>,
}

#[derive(Default)]
pub(super) struct Group {
    bytes: Vec<u8>,
    headers: Vec<(u32, TypeHandle)>,
    declarations: Vec<(Definition, u32)>,
    references: Vec<(u32, Definition)>,
}

impl Group {
    fn position(&self) -> u32 {
        self.bytes.len() as u32
    }

    pub(super) fn push(&mut self, value: u32) -> u32 {
        let at = self.position();
        self.bytes.extend_from_slice(&value.to_le_bytes());
        at
    }

    pub(super) fn point(&mut self, offset: u32, target: u32) {
        let value = target.wrapping_sub(offset);
        let at = offset as usize;
        self.bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    pub(super) fn declare(&mut self, key: Definition) {
        self.declarations.push((key, self.position()));
    }

    pub(super) fn reference(&mut self, key: Definition) {
        let at = self.push(0);
        self.references.push((at, key));
    }

    pub(super) fn descriptor(&mut self, handle: TypeHandle) -> u32 {
        let at = self.push(0);
        self.headers.push((at, handle));
        at
    }

    pub(super) fn string(&mut self, class: TypeHandle, value: &str) -> Option<u32> {
        let units: Vec<_> = value.encode_utf16().collect();
        let bytes = crate::stringgen::string_blob_bytes(&units).ok()?;
        self.descriptor(class);
        let address = self.position();
        self.bytes.extend_from_slice(&bytes);
        self.bytes.resize(self.bytes.len().next_multiple_of(4), 0);
        Some(address)
    }
}

/// A call to the directory returns the address of the data just after its code.
fn begin_directory(
    text: &mut Vec<u8>,
    symbols: &mut [Symbol<'_>],
    machine: lamella_elf::Machine,
    name: &'static str,
) -> Option<(usize, u32)> {
    let index = symbols
        .iter()
        .position(|s| s.name == name && s.section == SymbolSection::Undefined)?;
    text.resize(text.len().next_multiple_of(4), 0);
    let start = u32::try_from(text.len()).ok()?;
    let entry = match machine {
        lamella_elf::Machine::Arm => {
            // ADR r0, #0 uses the aligned PC four bytes ahead. BX lr returns that address.
            text.extend_from_slice(&[0x00, 0xa0, 0x70, 0x47]);
            start | 1
        }
        lamella_elf::Machine::RiscV => {
            // AUIPC a0, 0 reads the PC. ADDI a0, a0, 12 skips these three instructions.
            for instruction in [0x0000_0517u32, 0x00c5_0513, 0x0000_8067] {
                text.extend_from_slice(&instruction.to_le_bytes());
            }
            start
        }
    };
    symbols[index] = Symbol {
        name,
        value: entry,
        size: 0,
        binding: Binding::Global,
        kind: SymbolType::Func,
        section: SymbolSection::Text,
    };
    Some((index, start))
}

impl Records {
    pub(super) fn array(
        &mut self,
        handle: TypeHandle,
        rank: u32,
        element: TypeHandle,
        layout: Option<&cil::ArrayElement>,
    ) -> Option<()> {
        let entry = self.arrays.entry(handle).or_insert(ArrayType {
            rank,
            element,
            layout: None,
        });
        if (entry.rank, entry.element) != (rank, element) {
            return None;
        }
        if let Some(layout) = layout {
            entry.layout = Some((layout.element_kind, layout.element_cast_class));
        }
        self.handles.insert(element);
        Some(())
    }

    pub(crate) fn array_element(&self, handle: TypeHandle) -> Option<TypeHandle> {
        Some(self.arrays.get(&handle)?.element)
    }

    pub(super) fn images(
        &mut self,
        name: &'static str,
        records: Group,
        types: Vec<(u32, TypeHandle)>,
    ) {
        self.handles
            .extend(records.headers.iter().chain(&types).map(|&(_, h)| h));
        self.images = Some(ImageDirectory {
            name,
            records,
            types,
        });
    }

    pub(super) fn insert(&mut self, owner: TypeHandle, group: Group) {
        self.handles.insert(owner);
        self.handles.extend(group.headers.iter().map(|&(_, h)| h));
        self.groups.insert(owner, group);
    }

    /// A library can supply the only copy of a descriptor. A directory or
    /// signature refers to its first word, past the vtable at the symbol.
    pub(crate) fn imports(&self, descriptors: &[TypeMeta]) -> BTreeMap<u32, i32> {
        descriptors
            .iter()
            .filter(|meta| meta.laid_by_owner && self.handles.contains(&meta.handle))
            .map(|meta| (meta.handle.0, meta.vtable.len() as i32 * 4))
            .collect()
    }

    /// Both emitters append these aligned bytes at the end of the descriptor symbol.
    pub(crate) fn bytes(&self, handle: TypeHandle) -> &[u8] {
        self.groups.get(&handle).map_or(&[], |g| &g.bytes)
    }

    /// The directories search only the types the linker keeps. Ordinary
    /// relocations retain the assembly and module classes, and each live
    /// group's object headers, signatures and inherited declarations.
    pub(crate) fn emit(
        &self,
        text: &mut Vec<u8>,
        symbols: &mut [Symbol<'_>],
        relocations: &mut Vec<Relocation>,
        machine: lamella_elf::Machine,
        descriptor: impl Fn(u32) -> Option<(u32, i32)>,
    ) -> Option<()> {
        let (abs32, optional, relative) = match machine {
            lamella_elf::Machine::Arm => {
                use lamella_elf::arm::*;
                (R_ARM_ABS32, R_LAMELLA_ABS32_IF_KEPT, R_LAMELLA_REL_DESC)
            }
            lamella_elf::Machine::RiscV => {
                use lamella_elf::riscv::*;
                (R_RISCV_32, R_LAMELLA_ABS32_IF_KEPT, R_LAMELLA_REL_DESC)
            }
        };
        let mut entry_points = BTreeMap::<Definition, Vec<u32>>::new();
        if let Some(ImageDirectory {
            name,
            records,
            types,
        }) = &self.images
        {
            let (index, start) = begin_directory(text, symbols, machine, name)?;
            let base = u32::try_from(text.len()).ok()?;
            text.extend_from_slice(&records.bytes);
            // Keep the two classes whose instances the directory returns. Each type
            // in the search list has a zero address if the linker discards it.
            for (entries, kind) in [(&records.headers, abs32), (types, optional)] {
                for &(site, handle) in entries {
                    let (symbol, addend) = descriptor(handle.0)?;
                    relocations.push(Relocation {
                        offset: base.checked_add(site)?,
                        symbol,
                        kind,
                        addend,
                    });
                }
            }
            for &(site, method) in &records.references {
                entry_points
                    .entry(method)
                    .or_default()
                    .push(base.checked_add(site)?);
            }
            symbols[index].size = u32::try_from(text.len()).ok()? - start;
        }
        if self.groups.is_empty() {
            return entry_points.is_empty().then_some(());
        }
        let (directory, start) = begin_directory(text, symbols, machine, self.name)?;
        text.extend_from_slice(&u32::try_from(self.groups.len()).ok()?.to_le_bytes());
        let mut declarations = BTreeMap::new();
        let mut references = Vec::new();
        for (&handle, group) in &self.groups {
            let (symbol, words) = descriptor(handle.0)?;
            let owner = symbols.get(symbol as usize)?;
            if owner.binding != Binding::Global || owner.section != SymbolSection::Text {
                return None;
            }
            let base = owner
                .size
                .checked_sub(u32::try_from(group.bytes.len()).ok()?)?;
            let address = owner.value.checked_add(base)?;
            for addend in [words, i32::try_from(base).ok()?] {
                let offset = u32::try_from(text.len()).ok()?;
                text.extend_from_slice(&[0; 4]);
                relocations.push(Relocation {
                    offset,
                    symbol,
                    kind: optional,
                    addend,
                });
            }
            for &(site, target) in &group.headers {
                let (symbol, addend) = descriptor(target.0)?;
                relocations.push(Relocation {
                    offset: address.checked_add(site)?,
                    symbol,
                    kind: abs32,
                    addend,
                });
            }
            for &(key, at) in &group.declarations {
                let addend = i32::try_from(base.checked_add(at)?).ok()?;
                declarations.insert(key, (symbol, addend));
                // Assembly.EntryPoint returns the same MethodInfo object as a
                // lookup on the declaring type. Its first word points to the
                // declaration that holds the signature and attribute keys.
                if let Some(sites) = entry_points.remove(&key) {
                    let &(payload, _) =
                        group.references.iter().find(|(_, method)| *method == key)?;
                    let addend = i32::try_from(base.checked_add(payload)?).ok()?;
                    for offset in sites {
                        relocations.push(Relocation {
                            offset,
                            symbol,
                            kind: relative,
                            addend,
                        });
                    }
                }
            }
            for &(site, key) in &group.references {
                references.push((address.checked_add(site)?, key));
            }
        }
        // The declaring type can follow the reflected type in the object.
        for (offset, key) in references {
            let &(symbol, addend) = declarations.get(&key)?;
            relocations.push(Relocation {
                offset,
                symbol,
                kind: relative,
                addend,
            });
        }
        symbols[directory].size = u32::try_from(text.len()).ok()? - start;
        entry_points.is_empty().then_some(())
    }
}
