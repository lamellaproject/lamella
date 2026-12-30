//! The GC stack-map RECORD MODEL shared by every record-emitting backend: the `.lamella_stackmaps`
//! record modes and root kinds, the record encoder, the anchor-seam extern list the PINNED analysis
//! keys on, and one assembly's GLOBAL-roots statics record. ARM32 and RISC-V emit the SAME
//! byte format (`lamella-linker` gathers both machines' records into one pointer table, and each
//! target's runtime-support walker reads the same layout), so the model lives here rather than
//! being forked per backend. Per-target pieces stay in the backends: which slot a value lives in
//! ([`crate::arm32`]'s `spilled_slot_offsets` vs the RISC-V spilled frame) and each function's
//! frame constants.

use alloc::vec::Vec;
use lamella_ir::{Function, Inst, MirType, ValueId};

/// `.lamella_stackmaps` record mode: one METHOD_SLOTS record per safepoint-bearing method --
/// `frame_words`/`ret_lr_word` give the fixed frame hop, `roots` enumerate EVERY ref-typed slot
/// (liveness-free; sound because refs are memory-homed across safepoints and ref slots are
/// zero-initialized at the prologue). The record layout, little-endian, word-aligned:
///
/// ```text
///   u32 func_addr    (absolute reloc -- R_ARM_ABS32 / R_RISCV_32 -- to the function symbol;
///                     on ARM bit 0 = Thumb, mask before matching)
///   u32 code_size    (a PC matches iff func_addr <= (pc & !1) < func_addr + code_size)
///   u16 mode         (1 = METHOD_SLOTS, 2 = STATICS)
///   u16 frame_words  (SP delta from the stopped SP to the caller's SP, in words)
///   u16 ret_lr_word  (word offset from the stopped SP of the saved return address -- LR on ARM,
///                     RA on RISC-V)
///   u16 root_count
///   u16 roots[root_count]   bits[13:0] = slot WORD offset from SP, bits[15:14] = kind
///   (pad to u32)
/// ```
pub const STACKMAP_MODE_METHOD_SLOTS: u16 = 1;
/// `.lamella_stackmaps` record mode 2: GLOBAL roots in a fixed RAM region -- `func_addr` holds the
/// region base ADDRESS (no relocation), `code_size` the region size in bytes, and each root's
/// word offset indexes the region. Emitted once per assembly for its ref-bearing static rows.
pub const STACKMAP_MODE_STATICS: u16 = 2;
/// Root kind: an object reference -- points at an object header; relocate = rewrite to the moved
/// header.
pub const STACKMAP_KIND_OBJECT_REF: u16 = 0;
/// Root kind: a managed (maybe-interior, maybe-non-heap) pointer -- the collector range-checks it
/// and, when it lands in the heap, resolves the owning allocation and rebases by the move delta.
pub const STACKMAP_KIND_MANAGED_PTR: u16 = 1;
/// Root kind: a PINNED object reference -- the referenced object must not move while this frame is
/// live, because the frame (a runtime seam body) derived a raw native pointer from it that a parked
/// native callee still holds (e.g. `recv_poll`'s buffer across an Io park).
pub const STACKMAP_KIND_PINNED: u16 = 2;
/// Root kind: a Python tagged value -- traced only when its tag marks a heap pointer (reserved for
/// the C# tier; the Python lowering's `PyValue` slots take it).
pub const STACKMAP_KIND_TAGGED: u16 = 3;

/// The sentinel `ValueType` layout handle marking a one-word ObjectRef CELL: an ADDRESS-taken
/// reference local, memory-homed so `&local` is a real pointer (a `ref`/`out` reference parameter),
/// whose word is STILL enumerated as an `ObjectRef` GC root.
///
/// **THE SENTINEL IS AN IDENTITY, NOT A SIGNAL.** What a slot contributes to the collector is
/// answered by [`slot_roots`], where a ref cell is not a special case at all -- it is the ordinary
/// trace map `RefWords::at_word(0)`. All this handle marks is that the cell is not any metadata
/// type. It is chosen outside the metadata-token space (no type token is `0xFFFF_FFFF` -- the table
/// is the high byte, `0x00..=0x2B`) and distinct from a plain scalar cell's `TypeHandle(0)`. A stack
/// cell never gets a descriptor, so the handle is never looked up for layout --
/// `InitStruct`/`FieldLoad`/`FieldStore`/`FieldAddr` are all size/offset-based.
pub(crate) const REF_CELL_HANDLE: lamella_ir::TypeHandle = lamella_ir::TypeHandle(0xFFFF_FFFF);

/// The sentinel `ValueType` layout handle marking a frame-materialized EXCEPTION OBJECT cell: the
/// `[TypeDesc*][payload...]` slot a binding `catch` lays so the caught exception is an object rather
/// than a bare tag (see `cil::materialize_catch_binding`). Like [`REF_CELL_HANDLE`] it lives outside
/// the metadata-token space and is never looked up for layout -- `InitStruct`/`FieldAddr` are
/// size-and-offset-based.
///
/// **IT IS DELIBERATELY NOT `REF_CELL_HANDLE`, and the difference is the whole point of a second
/// sentinel.** A ref cell's word 0 is enumerated as an `ObjectRef` root because it holds a reference the
/// collector must trace and relocate. This cell's word 0 is a DESCRIPTOR ADDRESS, not a heap reference,
/// and a mark-compact collector REWRITES what it accepts as a root, so enumerating it would corrupt the
/// header. Its fields are zero but one: the word that holds the message the throw put in flight, which
/// is a heap string whenever the message was made at run time. Its trace map names that word alone, so
/// the root walk visits the message and moves the cell's copy with the string, and leaves the header
/// untouched.
pub(crate) const EXCEPTION_CELL_HANDLE: lamella_ir::TypeHandle =
    lamella_ir::TypeHandle(0xFFFF_FFFE);

/// Whether `handle` marks a FRAME CELL rather than a metadata type -- the anonymous scalar cell
/// (`TypeHandle(0)`), [`REF_CELL_HANDLE`], or [`EXCEPTION_CELL_HANDLE`].
///
/// **A FRAME CELL HAS NO TYPE IDENTITY TO RESPELL, WHICH IS WHY `build::rebase_identities` MUST ASK
/// THIS BEFORE IT REBASES A `ValueType` SLOT.** That pass exists to turn an identity the OWNER minted
/// out of its own tables into the CALLER's spelling. These three are minted by the LOWERING, out of
/// no tables at all: the doc comments above say they live outside the metadata-token space and are
/// never looked up for layout. Handing one to the rebase asks which of the caller's types occupies
/// row `0x00000000` or `0xFFFFFFFF`, and the honest answer -- none -- came back as a refusal of the
/// whole body.
///
pub(crate) fn is_frame_cell_handle(handle: lamella_ir::TypeHandle) -> bool {
    matches!(
        handle,
        lamella_ir::TypeHandle(0) | REF_CELL_HANDLE | EXCEPTION_CELL_HANDLE
    )
}

/// Whether `ty` is a [`REF_CELL_HANDLE`] reference cell -- a memory-homed reference local whose word
/// the GC must trace as an object reference.
///
/// **TEST-ONLY.** No emitter asks this question: the entry zero-init and the root record builder
/// both go through [`slot_roots`], where a ref cell is not a special case but the ordinary value
/// `RefWords::at_word(0)`. What this predicate serves is a test asserting that a memory-homed
/// reference local really does take the sentinel handle -- a claim about the LOWERING, worth pinning
/// independently of who reads the handle afterwards.
#[cfg(test)]
pub(crate) fn is_ref_cell(ty: MirType) -> bool {
    matches!(ty, MirType::ValueType { handle, .. } if handle == REF_CELL_HANDLE)
}

/// Every GC root one value's frame slot contributes, as `(byte offset from the slot base, kind)`.
///
/// **THE POINT OF THIS FUNCTION IS THAT TWO PLACES MUST AGREE, AND AGREEING BY CONVENTION IS NOT
/// ENOUGH.**
/// The per-method record builder says which words the collector VISITS; the entry zero-init says
/// which words are guaranteed to read null before anything writes them. A word in the first list and
/// not the second is stack garbage traced -- and RELOCATED -- as a pointer; a word in neither is a
/// live reference the collector never sees. Both backends had their own copy of the first rule and a
/// differently-shaped copy of the second, welded by a comment saying "in LOCKSTEP".
///
/// A VALUE-TYPE cell contributes one root per reference word of its trace map, which is what makes a
/// reference inside a struct local a root at all -- see [`MirType::ValueType`]'s `refs`. Both
/// sentinel cells fall out of the same rule rather than needing an arm: a ref cell's map is word 0,
/// an exception cell's is the word that holds its message, or empty when none is stored.
pub(crate) fn slot_roots(ty: MirType, pinned: bool) -> impl Iterator<Item = (u32, u16)> {
    let scalar = match ty {
        MirType::ObjectRef | MirType::ManagedPtr if pinned => Some(STACKMAP_KIND_PINNED),
        MirType::ObjectRef => Some(STACKMAP_KIND_OBJECT_REF),
        MirType::ManagedPtr => Some(STACKMAP_KIND_MANAGED_PTR),
        MirType::PyValue => Some(STACKMAP_KIND_TAGGED),
        _ => None,
    };
    let interior = match ty {
        MirType::ValueType { refs, .. } => Some(refs),
        _ => None,
    };
    scalar
        .map(|kind| (0u32, kind))
        .into_iter()
        .chain(
            interior
                .into_iter()
                .flat_map(|refs| refs.offsets().map(|off| (off, STACKMAP_KIND_OBJECT_REF))),
        )
}

/// The runtime-support seams a green thread can be switched away inside (or a collection can run
/// inside): the ANCHOR-writing externs. A frame that passes a `RefToInt`-derived raw pointer into
/// one of these can be parked there arbitrarily long, so the source ObjectRef's slot is emitted
/// [`STACKMAP_KIND_PINNED`]. This list mirrors the anchor shims in `tools/runtime/runtime-support` (and
/// their `tools/runtime/runtime-support-riscv` twins -- the seam NAMES are target-independent). A shim this
/// list does not name is a call a thread can wait in while the collector moves the arrays it was given.
pub(crate) const ANCHOR_SEAM_EXTERNS: &[&str] = &[
    "lamella_thread_yield",
    "lamella_thread_join",
    "lamella_thread_join_timeout",
    "lamella_thread_sleep",
    "lamella_thread_connect_poll",
    "lamella_thread_accept_poll",
    "lamella_thread_send_poll",
    "lamella_thread_recv_poll",
    "lamella_thread_udp_send_to",
    "lamella_thread_udp_receive_from",
    "lamella_gc_alloc",
    "lamella_gc_new",
    "lamella_gc_force",
    "lamella_gc_wait",
    "lamella_gc_reregister",
    "lamella_monitor_enter",
    "lamella_monitor_wait",
    "lamella_monitor_wait_timeout",
    "lamella_monitor_try_enter_timeout",
    "lamella_initializer_wait",
    "lamella_string_substring",
    "lamella_string_repeat",
    "lamella_char_to_string",
    "lamella_double_to_string",
    "lamella_single_to_string",
    "lamella_double_to_fixed",
    "lamella_double_to_exponential",
    "lamella_gc_walk_roots",
    "lamella_gc_count_roots",
];

/// One assembly's static region as the OBJECT path emits it: the linker-placed region
/// symbol's identity, its byte size, and its GLOBAL-roots (mode 2) stack-map record rows. The
/// region has NO fixed address -- every `ldsfld`/`stsfld` and the record's base word carry
/// relocations against `__lamella_statics_<suffix>`, and `lamella-linker` places the region in a RAM
/// window and defines the symbol. The record's `func_addr` word is therefore emitted 0 + reloc
/// (exactly like a method record's), so the walker reads the LINKED base with no format change.
#[derive(Debug, Clone, Default)]
pub struct AssemblyStatics {
    /// The assembly-identity suffix both symbol names derive from: EIGHT lowercase hex digits
    /// (fnv1a32 of the assembly's CIL bytes -- the same hash that prefixes a library object's
    /// internal `L<hash>.f<rid>` symbols). The linker's region matcher REQUIRES the 8-hex shape.
    pub suffix: alloc::string::String,
    /// The region's size in bytes includes the two words reserved before the fields.
    /// The linker uses the first region's pair for the pending exception. Only the
    /// second word holds a reference that the collector must trace.
    pub region_bytes: u32,
    /// Root entries, encoded exactly like a method record's: word offset | kind << 14.
    pub roots: Vec<u16>,
    /// Code names a constructed type's static fields by their place here
    /// ([`lamella_ir::StaticOwner::Constructed`]). The linker also uses this list to
    /// drop exception storage when the code that needs it is absent.
    pub constructed: Vec<ConstructedRegion>,
    /// Where the first reference stands that its region's roots cannot name, in bytes from that region's start: past
    /// [`STATICS_RECORD_REACH`]. It is this region or a constructed type's. `None` when the records name every one. A
    /// build that emits them refuses the other case.
    pub unrecorded: Option<u32>,
}

/// A static region that the linker keeps only when live code names it.
#[derive(Debug, Clone, Default)]
pub struct ConstructedRegion {
    /// The type's canonical spelling or the name of private exception storage.
    pub name: alloc::string::String,
    /// A hash over the assemblies that declare the types which the spelling names: two assemblies can each
    /// declare a type of one name, and those are two types.
    pub declared_in: u32,
    /// The region's size in bytes. No word of it is reserved.
    pub region_bytes: u32,
    /// Root entries, as [`AssemblyStatics::roots`] has them, counted from the region's first word.
    pub roots: Vec<u16>,
}

impl ConstructedRegion {
    /// The RAM region symbol the linker defines (`__lamella_typestatics_<hash>.<spelling>`).
    #[must_use]
    pub fn region_symbol(&self) -> alloc::string::String {
        self.symbol(lamella_elf::TYPE_STATICS_PREFIX)
    }

    /// The region's mode-2 record's data symbol (`__lamella_smtype_<hash>.<spelling>`).
    #[must_use]
    pub fn record_symbol(&self) -> alloc::string::String {
        self.symbol(lamella_elf::STACKMAP_TYPE_STATICS_PREFIX)
    }

    fn symbol(&self, prefix: &str) -> alloc::string::String {
        alloc::format!("{prefix}{:08x}.{}", self.declared_in, self.name)
    }
}

/// The bit in a statics relocation's payload, in both backends' encodings, that says it names a constructed
/// type's region: the bits below are the type's place in [`AssemblyStatics::constructed`]. A payload without
/// it is 0 for the assembly's own region, and an ordinal and one for a reference's.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub(crate) const TYPE_STATICS_PAYLOAD: u32 = 0x0080_0000;

/// The place of a constructed type in [`AssemblyStatics::constructed`], from a statics relocation's payload,
/// or `None` for an assembly's region.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub(crate) fn type_statics_place(payload: u32) -> Option<u16> {
    (payload & TYPE_STATICS_PAYLOAD != 0).then_some(payload as u16)
}

/// The constructed types' regions that one object's code names, with the names of their symbols. Both backends
/// lay the same symbols and records from it.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub(crate) struct NamedTypeRegions<'s> {
    named: Vec<NamedTypeRegion<'s>>,
}

#[cfg(any(feature = "arm32", feature = "riscv32"))]
struct NamedTypeRegion<'s> {
    place: u16,
    region: &'s ConstructedRegion,
    symbol: alloc::string::String,
    record: alloc::string::String,
}

#[cfg(any(feature = "arm32", feature = "riscv32"))]
impl<'s> NamedTypeRegions<'s> {
    /// The regions at `places` in `statics`' list, each once and in the list's order.
    pub(crate) fn new(
        statics: Option<&'s AssemblyStatics>,
        places: impl Iterator<Item = u16>,
    ) -> NamedTypeRegions<'s> {
        let places: alloc::collections::BTreeSet<u16> = places.collect();
        let named = places
            .into_iter()
            .map(|place| {
                let region = statics
                    .and_then(|statics| statics.constructed.get(usize::from(place)))
                    .expect("the build lists each constructed type whose statics its code names");
                NamedTypeRegion {
                    place,
                    region,
                    symbol: region.region_symbol(),
                    record: region.record_symbol(),
                }
            })
            .collect();
        NamedTypeRegions { named }
    }

    /// Adds each region to `symbols`, undefined and with its size, for the link to lay. The answer has each
    /// region's symbol by its place.
    pub(crate) fn add_symbols<'n>(
        &'n self,
        symbols: &mut Vec<lamella_elf::Symbol<'n>>,
    ) -> alloc::collections::BTreeMap<u16, u32> {
        let mut index = alloc::collections::BTreeMap::new();
        for named in &self.named {
            index.insert(named.place, symbols.len() as u32);
            symbols.push(lamella_elf::Symbol {
                name: &named.symbol,
                value: 0,
                size: named.region.region_bytes,
                binding: lamella_elf::Binding::Global,
                kind: lamella_elf::SymbolType::NoType,
                section: lamella_elf::SymbolSection::Undefined,
            });
        }
        index
    }

    /// Appends the GLOBAL-roots record of each region that holds a reference: the record of an assembly's own
    /// region, under a name that the link knows it by. `regions` is [`Self::add_symbols`]' answer and
    /// `absolute` the relocation that writes the region's address. Every object that names the region has the
    /// same record, so each is weak and the link takes one.
    pub(crate) fn add_records<'n>(
        &'n self,
        regions: &alloc::collections::BTreeMap<u16, u32>,
        absolute: u32,
        text: &mut Vec<u8>,
        symbols: &mut Vec<lamella_elf::Symbol<'n>>,
        relocations: &mut Vec<lamella_elf::Relocation>,
    ) {
        for named in self.named.iter().filter(|named| !named.region.roots.is_empty()) {
            while !text.len().is_multiple_of(4) {
                text.push(0);
            }
            let offset = text.len() as u32;
            let region = named.region;
            encode_stackmap_record(text, 0, region.region_bytes, STACKMAP_MODE_STATICS, 0, 0, &region.roots);
            symbols.push(lamella_elf::Symbol {
                name: &named.record,
                value: offset,
                size: text.len() as u32 - offset,
                binding: lamella_elf::Binding::Weak,
                kind: lamella_elf::SymbolType::NoType,
                section: lamella_elf::SymbolSection::Text,
            });
            relocations.push(lamella_elf::Relocation {
                offset,
                symbol: regions[&named.place],
                kind: absolute,
                addend: 0,
            });
        }
    }
}

/// How far into a static region a root's 14 bits reach, in bytes.
pub const STATICS_RECORD_REACH: u32 = 0x4000 * 4;

impl AssemblyStatics {
    /// The RAM region symbol the linker defines (`__lamella_statics_<suffix>`).
    #[must_use]
    pub fn region_symbol(&self) -> alloc::string::String {
        alloc::format!("{}{}", lamella_elf::STATICS_BASE_PREFIX, self.suffix)
    }

    /// The mode-2 statics record's data symbol (`__lamella_smstat_<suffix>`).
    #[must_use]
    pub fn record_symbol(&self) -> alloc::string::String {
        alloc::format!("{}{}", lamella_elf::STACKMAP_STATICS_PREFIX, self.suffix)
    }
}

/// Encodes one `.lamella_stackmaps` record (see [`STACKMAP_MODE_METHOD_SLOTS`] for the layout).
/// The `func_addr` word is emitted 0 for a method record -- the absolute relocation the caller
/// registers patches it -- and holds the region base for a statics record.
pub(crate) fn encode_stackmap_record(
    out: &mut Vec<u8>,
    func_addr: u32,
    code_size: u32,
    mode: u16,
    frame_words: u16,
    ret_lr_word: u16,
    roots: &[u16],
) {
    out.extend_from_slice(&func_addr.to_le_bytes());
    out.extend_from_slice(&code_size.to_le_bytes());
    out.extend_from_slice(&mode.to_le_bytes());
    out.extend_from_slice(&frame_words.to_le_bytes());
    out.extend_from_slice(&ret_lr_word.to_le_bytes());
    out.extend_from_slice(&(roots.len() as u16).to_le_bytes());
    for &root in roots {
        out.extend_from_slice(&root.to_le_bytes());
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// The values whose slots must be emitted [`STACKMAP_KIND_PINNED`], because a raw pointer derived from
/// them must stay valid across a collection:
///
/// * an object reference or managed pointer converted to a NATIVE INT (`ToNativeInt`), which is what
///   a `fixed` statement does. Any allocation can collect, so the object must not move while the
///   pointer is in use;
/// * an ObjectRef a `RefToInt` derives a raw pointer from, in a function that `CallNative`s an anchor
///   seam (see [`ANCHOR_SEAM_EXTERNS`]). Elsewhere a `RefToInt` feeds bitmask arithmetic, which ends
///   before the next safepoint.
pub(crate) fn pinned_values(func: &Function, externs: &[alloc::string::String]) -> Vec<bool> {
    let mut pinned = alloc::vec![false; func.value_types.len()];
    for block in &func.blocks {
        for (_, inst) in &block.insts {
            if let Inst::Convert {
                value,
                kind: lamella_ir::ConvKind::ToNativeInt,
            } = inst
            {
                if matches!(func.value_type(*value), Some(MirType::ObjectRef | MirType::ManagedPtr)) {
                    pinned[value.index()] = true;
                }
            }
        }
    }
    let parks_or_allocates = func.blocks.iter().any(|b| {
        b.insts.iter().any(|(_, i)| {
            matches!(i, Inst::CallNative { symbol, .. }
                if externs
                    .get(*symbol as usize)
                    .is_some_and(|n| ANCHOR_SEAM_EXTERNS.contains(&n.as_str())))
        })
    });
    if !parks_or_allocates {
        return pinned;
    }
    for block in &func.blocks {
        for (_, inst) in &block.insts {
            if let Inst::Convert {
                value,
                kind: lamella_ir::ConvKind::RefToInt,
            } = inst
            {
                if func.value_type(*value) == Some(MirType::ObjectRef) {
                    pinned[value.index()] = true;
                }
            }
        }
    }
    pinned
}

/// Direct calls to any of the class library's GC.Collect overloads. The
/// following dot separates the method name from its encoded signature.
pub(crate) fn collection_args<'a>(
    inst: &'a Inst,
    externs: &[alloc::string::String],
) -> Option<&'a [ValueId]> {
    let Inst::CallNative { symbol, args } = inst else {
        return None;
    };
    externs
        .get(*symbol as usize)?
        .starts_with("System.GC.Collect.")
        .then_some(args)
}

/// A method record names the same slots at every call. Before an explicit
/// collection, remove stale strong references left by earlier temporaries.
/// A slot can have several names on ARM. Preserve it if ANY name is live,
/// pinned or needed to marshal an argument. Addressable cells, structures
/// and interior pointers have their own lifetime rules and stay untouched.
pub(crate) fn dead_object_slots<T: Copy + Eq>(
    func: &Function,
    externs: &[alloc::string::String],
    offsets: &[T],
    live: &[ValueId],
    args: &[ValueId],
) -> Vec<T> {
    let pinned = pinned_values(func, externs);
    let mut keep: Vec<T> = live.iter().chain(args).map(|v| offsets[v.index()]).collect();
    for (v, &pin) in pinned.iter().enumerate() {
        if pin {
            keep.push(offsets[v]);
        }
    }
    let mut clear = Vec::new();
    for (v, ty) in func.value_types.iter().enumerate() {
        if *ty == MirType::ObjectRef && !keep.contains(&offsets[v]) && !clear.contains(&offsets[v]) {
            clear.push(offsets[v]);
        }
    }
    clear
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_collection_distinguishes_overloads_from_other_calls() {
        let names = [
            "System.GC.Collect..v".into(),
            "System.GC.Collect.iVSystem.GCCollectionMode;zz.v".into(),
            "System.GC.CollectAs.iVSystem.GCCollectionMode;zz.v".into(),
            "App.GC.Collect..v".into(),
        ];
        for symbol in 0..=4 {
            let call = Inst::CallNative { symbol, args: Vec::new() };
            assert_eq!(collection_args(&call, &names).is_some(), symbol < 2);
        }
    }

    #[test]
    fn explicit_collection_clears_only_dead_unpinned_object_slots() {
        use alloc::vec;
        use lamella_ir::{BasicBlock, BlockId, ConvKind, Terminator};
        use MirType::{I32, ManagedPtr, NativeInt, ObjectRef};

        let params = vec![ObjectRef, ObjectRef, ObjectRef, ObjectRef, ObjectRef, ManagedPtr];
        let mut value_types = params.clone();
        value_types.extend([NativeInt, I32]);
        let func = Function {
            params,
            value_types,
            ret: Some(ObjectRef),
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: (0..6).map(ValueId).collect(),
                insts: vec![
                    (ValueId(6), Inst::Convert { value: ValueId(2), kind: ConvKind::ToNativeInt }),
                    (ValueId(7), Inst::CallNative { symbol: 0, args: Vec::new() }),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let sites = crate::regalloc::safepoint_roots(&func, &func.value_types);
        let live = sites[0][1].as_deref().unwrap();
        assert_eq!(live, [ValueId(1)]);
        // The returned object occupies slot 0 after its earlier occupant.
        // Slot 4 holds a pin. The two dead copies share slot 8.
        let slots = [0, 0, 4, 8, 8, 12, 16, 20];
        assert_eq!(dead_object_slots(&func, &[], &slots, live, &[]), [8]);
        assert!(dead_object_slots(&func, &[], &slots, live, &[ValueId(4)]).is_empty());
    }

    #[test]
    fn direct_and_prefixed_anchors_count_each_function_once() {
        let source = r#"
anchor_seam_shim!("first");
emit_anchor!("__finalizing_", "first");
emit_anchor!("__finalizing_", "second");
emit_anchor!("", $name);
"#;
        assert_eq!(shims(source), ["first", "second"]);
    }

    /// The functions that a runtime's source gives an anchor shim, in order of name.
    fn shims(source: &'static str) -> Vec<&'static str> {
        let mut names: Vec<&str> = source
            .lines()
            .filter_map(|line| {
                let line = line.trim().strip_suffix(");")?;
                let name = if let Some(name) = line.strip_prefix("anchor_seam_shim!(") {
                    name
                } else {
                    line.strip_prefix("emit_anchor!(")?.split_once(',')?.1
                };
                name.trim().strip_prefix('"')?.strip_suffix('"')
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// [`ANCHOR_SEAM_EXTERNS`] AND THE RUNTIMES' SHIMS ARE ONE LIST. With a shim missing here, a thread that waits in
    /// that function holds the address of an array the collector is free to move, and what it then writes goes to where
    /// the array was. With a name here that no runtime shims, the collector has no anchor to walk that thread from.
    #[test]
    fn every_function_a_thread_can_wait_in_is_on_the_list() {
        let shared = concat!(
            include_str!("../../../tools/runtime/runtime-support/src/finalizers.rs"),
            include_str!("../../../tools/runtime/runtime-support/src/gc_controls.rs"),
        );
        let mut arm = shims(include_str!(
            "../../../tools/runtime/runtime-support/src/lib.rs"
        ));
        let mut riscv = shims(include_str!(
            "../../../tools/runtime/runtime-support-riscv/src/lib.rs"
        ));
        assert!(
            !riscv.is_empty(),
            "the RISC-V runtime's shims are read at all"
        );
        arm.extend(shims(shared));
        riscv.extend(shims(shared));
        arm.sort_unstable();
        let mut listed = ANCHOR_SEAM_EXTERNS.to_vec();
        listed.sort_unstable();
        assert_eq!(arm, listed, "the ARM runtime's shims, and the list");
        let unlisted: Vec<_> = riscv.iter().filter(|&name| !listed.contains(name)).collect();
        assert!(unlisted.is_empty(), "the RISC-V runtime shims functions the list does not name: {unlisted:?}");
    }
}
