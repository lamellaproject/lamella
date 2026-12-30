//! A minimal static linker over `lamella-elf` objects.

#![no_std]

extern crate alloc;

use alloc::borrow::Cow;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use lamella_elf::dispatch::{
    UNREAD_EXCEPTION_PREFIX, UNUSED_SLOT_TRAP, dynamic_alloc_record, exception_escape_record,
    finalizer_record, is_record,
};
use lamella_elf::{Archive, Binding, Machine, Object, ParsedRelocation, SymbolType, arm, riscv};

mod descriptor_copies;
mod slots;
use slots::{Slots, TableEntry};

const MANAGED_ENTRY: &str = "f0";
const THREAD_START: &str = "lamella_thread_start";
const THREAD_MAIN: &str = "lamella_thread_main";
const START_FINALIZERS: &str = "lamella_start_finalizers";
const REGISTER_ALLOCATION: &str = "lamella_gc_new";
const SERVICE_PREFIX: &str = "__finalizing_";
const WORKER_SWITCH: &str = "__lamella_worker_switch";
const FILTER_SWITCH: &str = "__lamella_filter_switch";
const WORKER_DOUBLE: &str = "__lamella_worker_double";
const RUNNING_INITIALIZER: &str = "__lamella_running_initializer";
const INITIALIZER_WAIT: &str = "lamella_initializer_wait";

/// A reason linking failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// A relocation references a symbol no input object defines.
    UndefinedSymbol(String),
    /// The named entry symbol is not defined by any input object.
    MissingEntry(String),
    /// Two input objects define the same global symbol.
    DuplicateSymbol(String),
    /// A relocation type the linker does not handle yet.
    UnsupportedRelocation(u32),
    /// A relocation's resolved offset does not fit its instruction encoding (an out-of-range call).
    RelocationOutOfRange(u32),
    /// No input objects were given, so the target machine is unknown.
    NoObjects,
    /// The input objects target different machines (an ARM object cannot link with a RISC-V one).
    MixedMachines,
    /// One managed object file passes the exception itself and another passes its message.
    MixedExceptionPayloads,
    /// The allocations of a type must agree on a finalizer in its vtable.
    InvalidFinalizer(String),
    /// The native entry has no direct call to Main for the scheduler startup.
    MissingFinalizerStartup(String),
    /// An absolute relocation (`R_ARM_ABS32`, `R_RISCV_32`) was found, but the link is base-agnostic
    /// (use [`link_at_base`], which knows the load address an absolute reference needs).
    AbsoluteNeedsBase,
    /// The managed statics regions (plus the EH word) need more RAM than the window allows --
    /// `needed` bytes against a `cap`-byte window. The default windows are deliberately small
    /// (they sit below the runtime-support worker-stack ladders); pass a bigger explicit window
    /// via [`link_with_archives_ram`] if the target's RAM plan has one.
    StaticsOverflow {
        /// The bytes the regions + EH word need together.
        needed: u32,
        /// The window's capacity in bytes.
        cap: u32,
    },
    /// An object carries initialized RAM data ([`lamella_elf::Object::data`]), from the section
    /// named, and this link builds an image whose startup copies none: placed and never copied, it
    /// would run as whatever RAM held at reset. Only [`link_gc_with_archives_ram_and_data`] links
    /// such an object, for an image whose startup copies the data run.
    InitializedDataNotCopied(String),
}

/// Which producer would have defined a symbol the link could not resolve.
///
/// The backend emits three families of external name and defines none of them itself, so an
/// unresolved one is a statement about a MISSING INPUT rather than about the program. The families
/// are told apart by shape alone, which is all the linker has: it reads symbols, not metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UndefinedProvider {
    /// A runtime-support seam (`lamella_gc_alloc`, the soft-float builtins, the thread and string
    /// helpers): supplied by the runtime-support archive built for the target ISA.
    RuntimeSupport,
    /// A managed method reached across an assembly boundary, spelled
    /// `Namespace.Type.Method.<params>.<return>`: supplied by the assembly that declares the type,
    /// which has to be built as a library object and included in the link.
    ManagedAssembly,
    /// A name the linker itself defines in a later pass (the statics windows, the type descriptors,
    /// the EH tag). Undefined here means an internal defect rather than a missing input.
    LinkerDefined,
    /// A name in none of the shapes above.
    Unknown,
}

/// Classifies an unresolved name by the shape the backend emitted it under.
///
/// Deliberately shape-based and total: every name reaches an arm, and the one arm that admits it
/// cannot be wrong about the others. The internal library form (`L<hash>.f<rid>`, the duplicate-name
/// demotion) contains a dot and would otherwise read as a managed method, so it is separated before
/// the dot is consulted.
fn undefined_provider(name: &str) -> UndefinedProvider {
    if name.starts_with("__lamella_") {
        return UndefinedProvider::LinkerDefined;
    }
    if name.starts_with("lamella_") {
        return UndefinedProvider::RuntimeSupport;
    }
    let demoted = name.strip_prefix('L').is_some_and(|rest| {
        rest.split_once(".f")
            .is_some_and(|(hash, rid)| {
                !hash.is_empty()
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    && !rid.is_empty()
                    && rid.bytes().all(|b| b.is_ascii_digit())
            })
    });
    if demoted {
        return UndefinedProvider::Unknown;
    }
    if name.contains('.') {
        return UndefinedProvider::ManagedAssembly;
    }
    UndefinedProvider::Unknown
}

impl core::fmt::Display for LinkError {
    /// Renders the failure as a sentence naming a cause, because the alternative a caller reaches
    /// for is the derived `Debug`, which prints a mangled symbol and nothing a reader can act on.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            LinkError::UndefinedSymbol(name) => {
                write!(f, "nothing in this link defines `{name}`")?;
                match undefined_provider(name) {
                    UndefinedProvider::RuntimeSupport => write!(
                        f,
                        " -- a runtime-support seam. The compiler emits calls to it and the \
                         runtime-support archive for this target defines it, so a link given no \
                         such archive cannot resolve it. Include the archive built for this \
                         target's ISA. (`lamella_gc_alloc` is reached by any allocation at all: a \
                         `new`, a boxed value, an array, a string join.)"
                    ),
                    UndefinedProvider::ManagedAssembly => write!(
                        f,
                        " -- a managed method in another assembly. Referencing that assembly at \
                         COMPILE time lets the call bind, but the link needs its CODE too: build \
                         the assembly as a library object and include it here."
                    ),
                    UndefinedProvider::LinkerDefined => write!(
                        f,
                        " -- a name the linker defines itself in a later pass, so this is an \
                         internal defect rather than a missing input."
                    ),
                    UndefinedProvider::Unknown => Ok(()),
                }
            }
            LinkError::MissingEntry(name) => {
                write!(f, "no input object defines the entry symbol `{name}`")
            }
            LinkError::DuplicateSymbol(name) => {
                write!(f, "two input objects define `{name}`")
            }
            LinkError::UnsupportedRelocation(kind) => {
                write!(f, "relocation type {kind} is not handled by this linker")
            }
            LinkError::RelocationOutOfRange(kind) => write!(
                f,
                "a relocation of type {kind} resolved too far to fit its instruction encoding"
            ),
            LinkError::NoObjects => {
                write!(f, "no input objects were given, so the target machine is unknown")
            }
            LinkError::MixedMachines => {
                write!(f, "the input objects target different machines")
            }
            LinkError::MixedExceptionPayloads => write!(
                f,
                "incompatible exception payload formats. Rebuild the program and its managed libraries together"
            ),
            LinkError::InvalidFinalizer(descriptor) => write!(
                f,
                "the finalizer records for `{descriptor}` must name one method in its vtable"
            ),
            LinkError::MissingFinalizerStartup(entry) => write!(
                f,
                "entry `{entry}` must call `{MANAGED_ENTRY}` directly for the finalizer service or foreground workers"
            ),
            LinkError::AbsoluteNeedsBase => write!(
                f,
                "an absolute relocation needs the address the image will be placed at, but this \
                 link is base-agnostic"
            ),
            LinkError::StaticsOverflow { needed, cap } => write!(
                f,
                "the managed statics need {needed} bytes against a {cap}-byte window"
            ),
            LinkError::InitializedDataNotCopied(section) => write!(
                f,
                "an object carries initialized RAM data, in `{section}`, and this image's startup \
                 does not copy it into RAM"
            ),
        }
    }
}

/// On ARM, a Thumb function symbol carries the Thumb state in its value's low bit (`answer` =
/// `offset | 1`). The linker normalizes to the even byte offset for layout + reach math (BL keeps a
/// halfword-even target); the Thumb bit is re-applied only to a Thumb executable's `e_entry`. On
/// other machines, and for non-ARM, the value passes through. (Mixed ARM/Thumb interworking, which
/// would need the bit to choose BL vs BLX, is out of scope -- the Lamella backend and `-mthumb` C
/// both produce Thumb.)
fn normalized_value(machine: Machine, value: u32) -> u32 {
    match machine {
        Machine::Arm => value & !1,
        Machine::RiscV => value,
    }
}

/// A linked image: the laid-out, relocated code plus where execution starts.
#[derive(Debug, Clone)]
pub struct LinkedImage {
    /// The combined, relocated `.text` (position-independent).
    pub text: Vec<u8>,
    /// The byte offset of the entry symbol within [`LinkedImage::text`].
    pub entry_offset: u32,
    /// Every defined symbol, as `(name, offset within text)`.
    pub symbols: Vec<(String, u32)>,
    /// The combined, relocated NON-ALLOCATED sections, as `(name, bytes)` in first-seen order --
    /// today the DWARF `.debug_*` family. Each input object's same-named contributions are
    /// concatenated (at their required alignment) and relocated in place, so a debugger reading the
    /// result sees one coherent set of debug sections for the whole image.
    ///
    /// Empty unless some input object carried debug info, so an ordinary image is untouched. These
    /// bytes are NOT part of [`Self::text`]: they occupy no target memory and are never loaded --
    /// they belong in the debug artifact a host-side debugger opens, alongside the flashed image.
    pub debug_sections: Vec<(String, Vec<u8>)>,
}

impl LinkedImage {
    /// Set the lower limit for calls that use Main's stack while Main waits.
    /// The runtime stores the end of its worker stacks in a read-only word.
    /// Startup can reserve more space below Main for the heap or other data.
    /// Both schedulers use the same memory plan. A program that needs neither
    /// scheduler has no word to fill.
    pub fn reserve_main_stack_above(&mut self, floor: u32) -> Result<(), LinkError> {
        for (name, site) in &self.symbols {
            if name.strip_prefix(SERVICE_PREFIX).unwrap_or(name) == "__lamella_main_stack_floor" {
                let workers = rd32(&self.text, *site as usize).ok_or(LinkError::RelocationOutOfRange(*site))?;
                encode_abs32_at(&mut self.text, *site, i64::from(floor.max(workers)))?;
            }
        }
        Ok(())
    }
}

/// Links `objects` into one image, with `entry` naming the start symbol. Each object's `.text` is
/// laid out in order (4-byte aligned), every relocation's symbol is resolved to its definition, and
/// the code is patched in place.
pub fn link(objects: &[Object], entry: &str) -> Result<LinkedImage, LinkError> {
    link_with_base(objects, entry, None, &[])
}

/// Like [`link`], but with the virtual address `text_base` at which the linked `.text` will be
/// placed -- so ABSOLUTE relocations (`R_ARM_ABS32`, `R_RISCV_32`, e.g. a function pointer) resolve
/// to real addresses, not image offsets. PC-relative relocations are unaffected (they ignore the
/// base), so the result is correct only at `text_base`. For a hosted ELF from
/// [`lamella_elf::write_executable`], `text_base` is the load base plus the header size
/// ([`lamella_elf::EXEC_TEXT_OFFSET`]). Base-agnostic [`link`] rejects an absolute relocation.
pub fn link_at_base(
    objects: &[Object],
    entry: &str,
    text_base: u32,
) -> Result<LinkedImage, LinkError> {
    link_with_base(objects, entry, Some(text_base), &[])
}

/// Like [`link_at_base`], but also resolving `residents` -- `(name, absolute address)` of functions
/// already present on the target (the on-board runtime) -- so the injected object's calls and data refs
/// to those names land on their real addresses. This is the RAM-injection delivery (REPL-against-AOT):
/// the host links a snippet to the RAM buffer it will write, with
/// the resident runtime's seams (`lamella_gc_alloc`, ...) resolved to the addresses it read from the
/// board. The result runs correctly only when loaded at `text_base`. A resident in flash, beyond a Thumb
/// `BL`'s +/-16 MB reach from a RAM buffer, is bridged automatically by an appended long-branch veneer.
pub fn link_at_base_with_residents(
    objects: &[Object],
    entry: &str,
    text_base: u32,
    residents: &[(&str, u32)],
) -> Result<LinkedImage, LinkError> {
    link_with_base(objects, entry, Some(text_base), residents)
}

/// As [`link_at_base`], but first runs function-level [`garbage_collect`] from `entry` -- dropping unused
/// code so its undefined externs fall out and the image shrinks (e.g. linking a program against a whole
/// corlib pulls only the reached methods).
pub fn link_at_base_gc(
    objects: &[Object],
    entry: &str,
    text_base: u32,
) -> Result<LinkedImage, LinkError> {
    link_gc_inner(
        objects,
        entry,
        &[],
        false,
        Some(text_base),
        None,
        DataInit::Refused,
    )
}

/// Re-exported from [`lamella_elf`] so the backend that NAMES descriptor symbols and the linker that
/// COLLECTS them here share ONE prefix. A descriptor unreachable from the entry is dropped (so its vtable
/// relocations cannot pin an otherwise-trimmed method); other data is retained wholesale.
pub use lamella_elf::TYPE_DESC_PREFIX;

/// Re-exported stack-map names (see [`lamella_elf`]): the backend NAMES record symbols with the
/// prefixes; this linker applies the record keep-rule by them and defines the start/end symbols
/// around the gathered pointer table.
pub use lamella_elf::{
    STACKMAP_END_SYMBOL, STACKMAP_RECORD_PREFIX, STACKMAP_START_SYMBOL, STACKMAP_STATICS_PREFIX,
    STACKMAP_TYPE_STATICS_PREFIX,
};

/// Re-exported return-address stack-map names (see [`lamella_elf`]): the backend contributes
/// per-function fragments in [`STACKMAP_GCMAP_SECTION`]; this linker synthesizes
/// [`STACKMAP_BLOB_SYMBOL`] from the fragments whose function survived, and defines
/// [`TEXT_BASE_SYMBOL`] at the image's `.text` start so a collector can turn a runtime return
/// address into a lookup key.
pub use lamella_elf::{STACKMAP_BLOB_SYMBOL, STACKMAP_GCMAP_SECTION, TEXT_BASE_SYMBOL};

/// Re-exported statics-layout names (see [`lamella_elf`]): the backend references regions and the
/// EH word by them; this linker lays the regions out in a RAM window, defines every symbol, and
/// brackets the span for a boot stub's zero loop.
pub use lamella_elf::{
    EH_TAG_SYMBOL, STATICS_BASE_PREFIX, STATICS_END_SYMBOL, STATICS_START_SYMBOL, TYPE_STATICS_PREFIX,
};

/// Re-exported data-run names (see [`lamella_elf::DATA_LOAD_SYMBOL`]): this linker lays every
/// object's initialized RAM data out as one run, in RAM with its bytes in flash, and defines the
/// three names a startup copies it by.
pub use lamella_elf::{DATA_END_SYMBOL, DATA_LOAD_SYMBOL, DATA_START_SYMBOL};

/// Every generic instantiation the given objects CARRY, by handle, ascending.
///
/// **THE COUNT IS OF WHAT THE IMAGE CONTAINS, WHICH IS WHY IT IS TAKEN HERE AND NOT IN THE AOT.**
/// A compile-time count, the collector's closed set, is an UPPER BOUND, and it overstates by far on a
/// program that monomorphizes: eight instantiations declared, two reached, six dead-stripped to
/// nothing. A caller who dead-stripped first is counted on the survivors, and one who did not is
/// counted on everything, which is right too, because that caller's image really does carry
/// everything. There is no phase to get wrong, because the question is about bytes and not about intent.
///
/// **IT IS A COUNT AND NO LIMIT.** What limits a program is its board's flash and RAM.
///
/// An instantiation is SELF-IDENTIFYING in a symbol table: its descriptor is
/// `__lamella_typedesc_<handle>` and its handle's table byte is
/// [`lamella_ir::INSTANTIATION_HANDLE_TABLE`], which no ordinary type's handle carries. So this
/// needs no manifest from the build and cannot drift from one.
///
/// **SCOPE, STATED BECAUSE A SILENT BOUND READS AS COVERAGE:** an instantiation with no
/// descriptor is not counted. That is every INTERFACE instantiation -- around half the closed set
/// of a real program -- which costs a tag and an itable entry and NO body.
#[must_use]
pub fn image_instantiations(objects: &[Object]) -> Vec<u32> {
    let mut handles: BTreeSet<u32> = BTreeSet::new();
    for obj in objects {
        for s in &obj.symbols {
            if !s.defined {
                continue;
            }
            let Some(digits) = s.name.strip_prefix(lamella_elf::TYPE_DESC_PREFIX) else {
                continue;
            };
            let Ok(handle) = digits.parse::<u32>() else {
                continue;
            };
            if handle >> 24 == lamella_ir::INSTANTIATION_HANDLE_TABLE {
                handles.insert(handle);
            }
        }
    }
    handles.into_iter().collect()
}

/// Function-level `--gc-sections`: builds the cross-object reference graph from `entry` -- following each
/// reached symbol's relocations, a function's calls AND a data symbol's references (a type descriptor's
/// base pointer, and the table entries a kept function dispatches through) -- keeps the reachable
/// functions, reachable descriptors, and all other data, then rebuilds each object re-laid-out with its
/// symbols and relocations remapped, so unused functions/descriptors and the undefined externs only they
/// referenced drop out.
///
/// A kept descriptor keeps its layout whole. Uncalled entries point to
/// [`UNUSED_SLOT_TRAP`]. When a call exists but no exception can reach it,
/// the trap names the omitted method so the fault address identifies it.
pub fn garbage_collect(objects: &[Object], entry: &str) -> Vec<Object> {
    let (objects, keep) = live_objects(objects, entry, &[], TableEntries::Called);
    trim_all(&objects, &keep, &[])
}

/// The names [`garbage_collect`] keeps from `entry`: a method a kept function dispatches to through
/// a table entry is in it, with everything that method calls, and a method a kept type merely lists
/// in its tables is not.
pub fn kept_names(objects: &[Object], entry: &str) -> BTreeSet<String> {
    let (_, keep) = live_objects(objects, entry, &[], TableEntries::Called);
    keep
}

/// The names [`garbage_collect`] keeps for a reason other than a vtable or itable slot: the same
/// walk from the same roots, except that it never follows a type descriptor's reference to a
/// function. A descriptor carries no other function pointer, so each such reference is one of its
/// vtable or itable slots.
///
/// A reachable allocation keeps the finalizer it registers even on this walk.
/// A method that only a slot keeps is absent here, and so is everything reached only through it:
/// the methods it calls, and theirs. A name in this set is reached some other way: by a call, by
/// code that takes its address (a delegate's target), or by data kept whole.
pub fn reachable_without_table_slots(objects: &[Object], entry: &str) -> BTreeSet<String> {
    let (_, keep) = live_objects(objects, entry, &[], TableEntries::Ignored);
    keep
}

/// Which of a kept descriptor's table entries a walk follows to the methods they name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableEntries {
    /// The entries a kept function dispatches through (the `slots` module): the dead-strip's rule.
    Called,
    /// None of them.
    Ignored,
}

/// A live allocation can require a private scheduler place. Follow the
/// selected scheduler's calls before discarding any functions or folding
/// identical bodies. The caller audit and the link use the same selection.
fn live_objects<'a>(
    objects: &'a [Object],
    entry: &str,
    optional_roots: &[&str],
    entries: TableEntries,
) -> (Cow<'a, [Object]>, BTreeSet<String>) {
    let mut objects = descriptor_copies::select(objects);
    let mut keep = reachable_from(&objects, entry, optional_roots, entries);
    if keep.contains(START_FINALIZERS) && keep.contains(MANAGED_ENTRY) {
        let replacements = service_exports(&objects);
        if !replacements.is_empty() {
            select_scheduler(objects.to_mut(), &replacements);
        }
    }
    if keep.contains(MANAGED_ENTRY) && (keep.contains(THREAD_START) || keep.contains(START_FINALIZERS)) {
        bind_worker_calls(objects.to_mut());
        keep = reachable_from(&objects, entry, optional_roots, entries);
    }
    (objects, keep)
}

/// Rebuilds every object against `keep`, EXCEPT the ones [`resolves_against_its_own_layout`] refuses
/// to move, which are passed through whole.
///
/// A trap takes the place of each unused method. A later trim keeps the
/// trap through the entries that name it.
fn trim_all(objects: &[Object], keep: &BTreeSet<String>, folds: &[(String, String)]) -> Vec<Object> {
    let mut slots = Slots::new(objects);
    // Folded functions still run. Their aliases must contribute their
    // calls and escaping receivers before we replace any entry.
    let aliases: BTreeSet<&str> = folds.iter().map(|(alias, _)| alias.as_str()).collect();
    for name in keep.iter().map(String::as_str).chain(aliases.iter().copied()) {
        slots.keep_caller(name, core::iter::empty());
    }
    let functions = defined_functions(objects);
    let mut traps = BTreeSet::new();
    let mut trimmed: Vec<Object> = objects
        .iter()
        .map(|obj| {
            let obj = retarget_unused_entries(obj, keep, &slots, &functions, &mut traps);
            match resolves_against_its_own_layout(&obj) {
                true => obj,
                false => trim_object(&obj, keep, &aliases),
            }
        })
        .collect();
    if let Some(first) = objects.first() {
        for name in traps {
            if !trimmed.iter().any(|obj| defines(obj, &name)) {
                trimmed.push(unused_slot_trap(first.machine, name));
            }
        }
    }
    trimmed
}

/// Every name some object defines as a function. A table entry is told apart from a descriptor's
/// other words by its target being a function, and that is asked of the DEFINITION: a program's copy
/// of a referenced type's descriptor names the owner's methods as undefined symbols, which carry no
/// type.
fn defined_functions(objects: &[Object]) -> BTreeSet<&str> {
    objects
        .iter()
        .flat_map(|obj| &obj.symbols)
        .filter(|s| s.defined && s.kind == SymbolType::Func && !s.name.is_empty())
        .map(|s| s.name.as_str())
        .collect()
}

/// Whether `obj` defines `name`.
fn defines(obj: &Object, name: &str) -> bool {
    obj.symbols.iter().any(|s| s.defined && s.name == name)
}

/// Redirects unused entries of kept descriptors and collects the trap
/// definitions the link needs. Each object imports each trap only once.
fn retarget_unused_entries(
    obj: &Object,
    keep: &BTreeSet<String>,
    slots: &Slots<'_>,
    functions: &BTreeSet<&str>,
    traps: &mut BTreeSet<String>,
) -> Object {
    let mut rewritten = obj.clone();
    if !slots.active() || !slots::records_dispatches(obj) {
        return rewritten;
    }
    let mut trap_indices = BTreeMap::new();
    for descriptor in &obj.symbols {
        if !descriptor.defined
            || descriptor.bss
            || descriptor.data
            || descriptor.section.is_some()
            || !descriptor.name.starts_with(TYPE_DESC_PREFIX)
            || !keep.contains(&descriptor.name)
        {
            continue;
        }
        let start = descriptor.value & !1;
        let end = start + descriptor.size;
        for r in rewritten
            .relocations
            .iter_mut()
            .filter(|r| r.offset >= start && r.offset < end)
        {
            let Some(target) = obj.symbols.get(r.symbol as usize) else {
                continue;
            };
            if !functions.contains(target.name.as_str()) {
                continue;
            }
            let Err(entry) = slots.follows(obj, &descriptor.name, r, &target.name) else {
                continue;
            };
            let trap = if slots.called(&descriptor.name, entry) {
                alloc::format!("{UNREAD_EXCEPTION_PREFIX}{}", target.name)
            } else {
                String::from(UNUSED_SLOT_TRAP)
            };
            r.symbol = *trap_indices.entry(trap).or_insert_with_key(|name| {
                traps.insert(name.clone());
                rewritten.symbols.push(lamella_elf::ParsedSymbol {
                    name: name.clone(),
                    value: 0,
                    size: 0,
                    binding: Binding::Global,
                    kind: SymbolType::Func,
                    defined: false,
                    section: None,
                    bss: false,
                    data: false,
                });
                rewritten.symbols.len() as u32 - 1
            });
        }
    }
    rewritten
}

/// Defines one faulting instruction under the requested name. ARM uses
/// Thumb's `udf #0` and RISC-V uses `ebreak`.
fn unused_slot_trap(machine: Machine, name: String) -> Object {
    let (text, value) = match machine {
        Machine::Arm => (alloc::vec![0x00, 0xde], 1),
        Machine::RiscV => (alloc::vec![0x73, 0x00, 0x10, 0x00], 0),
    };
    let size = text.len() as u32;
    Object {
        machine,
        text,
        text_align: 4,
        symbols: alloc::vec![
            lamella_elf::ParsedSymbol {
                name: String::new(),
                value: 0,
                size: 0,
                binding: Binding::Local,
                kind: SymbolType::NoType,
                defined: false,
                section: None,
                bss: false,
                data: false,
            },
            lamella_elf::ParsedSymbol {
                name,
                value,
                size,
                binding: Binding::Global,
                kind: SymbolType::Func,
                defined: true,
                section: None,
                bss: false,
                data: false,
            },
        ],
        relocations: Vec::new(),
        sections: Vec::new(),
        bss_len: 0,
        bss_align: 1,
        input_sections: Vec::new(),
        data: Vec::new(),
        data_align: 1,
        data_relocations: Vec::new(),
        data_sections: Vec::new(),
    }
}

/// Whether any of `obj`'s code relocations names a target the trim CANNOT PUT BACK: one that
/// addresses its section ([`needs_section`]) in a section this object does not record.
///
/// **SUCH AN OBJECT IS KEPT WHOLE, BECAUSE A SYMBOL-GRANULARITY TRIM CANNOT RE-ADDRESS IT.**
/// [`trim_object`] rebuilds an object by copying spans and re-pointing relocations at the symbols
/// they named, so a target survives the move when it has a size to be copied or a recorded section
/// to be kept whole with. One with neither cannot move:
///
///   * a SECTION symbol carries no name, and its relocation's offset into the section rides in the
///     ADDEND -- which on ARM is IMPLICIT, i.e. the instruction's own immediate field, so there is
///     not even an addend to rewrite. The addend also addresses the whole section rather than the
///     target's own bytes, so no per-symbol remap could be right.
///   * a size-0 definition is dropped by the trim whatever reaches it (see [`trim_object`]).
///
/// A real linker has the same limit and answers it the same way: `--gc-sections` works at SECTION
/// granularity and never splits a section it cannot re-address. [`retained_sections`] is that rule
/// for an object whose sections are recorded -- every object read from a file -- so this whole-object
/// fallback is left to one built in memory without them.
///
/// **A NAMED, SIZED LOCAL IS NOT HERE, AND THE OMISSION IS DELIBERATE.** It moves correctly: the
/// walk roots it (a relocation target's name is pushed whatever its binding), the trim keeps it, and
/// the relocation is re-pointed at its new position with the addend still measured from the symbol's
/// own base.
fn resolves_against_its_own_layout(obj: &Object) -> bool {
    let sections = sections_of_symbols(obj);
    obj.relocations
        .iter()
        .chain(&obj.data_relocations)
        .any(|r| {
            obj.symbols
                .get(r.symbol as usize)
                .is_some_and(needs_section)
                && sections.get(r.symbol as usize).copied().flatten().is_none()
        })
}

/// Each symbol's input section in `obj`, by symbol index: `None` for a symbol in no merged
/// read-only section -- undefined, `.bss`, a carried section's -- and for every symbol of an object
/// built in memory, which records no sections.
fn sections_of_symbols(obj: &Object) -> Vec<Option<usize>> {
    let mut of = alloc::vec![None; obj.symbols.len()];
    for (i, section) in obj.input_sections.iter().enumerate() {
        for &symbol in &section.symbols {
            if let Some(slot) = of.get_mut(symbol as usize) {
                *slot = Some(i);
            }
        }
    }
    of
}

/// Where `s` starts in its object's text. An ARM function's value carries the Thumb bit, which
/// names the instruction set rather than a byte; a data symbol's value is its byte, odd or not.
fn symbol_offset(obj: &Object, s: &lamella_elf::ParsedSymbol) -> u32 {
    match obj.machine == Machine::Arm && s.kind == SymbolType::Func {
        true => s.value & !1,
        false => s.value,
    }
}

/// Whether a reference to `s` addresses its SECTION rather than a span the symbol owns: a symbol
/// with no name (a section symbol, its offset into the section carried in the addend) or with no
/// size (a label). A symbol-by-symbol trim cannot move either alone -- see [`retained_sections`].
fn needs_section(s: &lamella_elf::ParsedSymbol) -> bool {
    s.defined && !s.bss && !s.data && s.section.is_none() && (s.name.is_empty() || s.size == 0)
}

/// The input sections of `obj` the trim keeps WHOLE, given the names `keep` holds.
///
/// A section is kept whole when something kept refers into it through a symbol that cannot be moved
/// alone ([`needs_section`]): a kept span's relocation to a section symbol or to a label, or a kept
/// global label inside it. A real linker's `--gc-sections` keeps the same unit. A section kept whole
/// carries all of its relocations, so one of them can reach a further section the same way, and
/// the set grows until nothing new is reached. A reference from code nothing keeps keeps nothing.
///
/// **A LOCAL LABEL KEEPS NOTHING BY ITS NAME.** `keep` holds names, and a local's name belongs to its
/// own object alone: every ARM object marks its code and data with `$t` and `$d` mapping symbols, so
/// one such name kept would keep every section, in every object, that carries one. A local can only
/// be referred to from its own object, by a relocation, and the first rule follows that.
fn retained_sections(
    obj: &Object,
    sections: &[Option<usize>],
    keep: &BTreeSet<String>,
) -> BTreeSet<usize> {
    let mut retained: BTreeSet<usize> = BTreeSet::new();
    for r in &obj.data_relocations {
        if keeps_its_target(obj.machine, r.kind)
            && obj
                .symbols
                .get(r.symbol as usize)
                .is_some_and(needs_section)
        {
            retained.extend(sections.get(r.symbol as usize).copied().flatten());
        }
    }
    let addresses_sections = obj.relocations.iter().any(|r| {
        obj.symbols
            .get(r.symbol as usize)
            .is_some_and(needs_section)
    });
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for (i, s) in obj.symbols.iter().enumerate() {
        if !s.defined || s.bss || s.data || s.section.is_some() || s.name.is_empty() {
            continue;
        }
        match s.size {
            0 => {
                if s.binding != Binding::Local && keep.contains(&s.name) {
                    retained.extend(sections[i]);
                }
            }
            size => {
                if addresses_sections
                    && (keep.contains(&s.name) || kept_regardless(obj, sections, i))
                {
                    let start = symbol_offset(obj, s);
                    spans.push((start, start + size));
                }
            }
        }
    }
    if !addresses_sections {
        return retained;
    }
    let spans = merged_spans(spans);
    let in_span = |offset: u32| {
        let after = spans.partition_point(|&(start, _)| start <= offset);
        after > 0 && offset < spans[after - 1].1
    };
    loop {
        let before = retained.len();
        for r in obj.relocations.iter().filter(|r| keeps_its_target(obj.machine, r.kind)) {
            let from_kept = in_span(r.offset)
                || retained.iter().any(|&i| {
                    let section = &obj.input_sections[i];
                    r.offset >= section.offset && r.offset < section.offset + section.size
                });
            if from_kept
                && obj
                    .symbols
                    .get(r.symbol as usize)
                    .is_some_and(needs_section)
            {
                retained.extend(sections.get(r.symbol as usize).copied().flatten());
            }
        }
        if retained.len() == before {
            return retained;
        }
    }
}

/// `spans` sorted and with every overlap merged, so no two returned spans share a byte.
fn merged_spans(mut spans: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    spans.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start < last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// The names [`garbage_collect`] keeps: everything the cross-object reference graph reaches from
/// `entry` and from each of `optional_roots`, plus everything [`kept_regardless`] keeps without
/// being reached. An optional root that no object defines reaches nothing. With
/// [`TableEntries::Called`] a kept descriptor's table entry is followed only once a kept function
/// dispatches through it (the `slots` module), and until then the walk sets it aside under its slot
/// or tag for a caller kept later to bring in; with [`TableEntries::Ignored`] none is followed.
///
/// **EXTRACTED SO THE FOLD PATH ASKS THE SAME QUESTION RATHER THAN ANSWERING IT AGAIN.**
/// [`link_gc_inner`] needs the reachable set MINUS the functions ICF folds away, which it cannot get
/// from [`garbage_collect`]'s objects-in/objects-out shape; before this split it walked a graph of
/// its own that followed a function's calls and NOTHING a data symbol references, so every
/// descriptor, string blob and statics record fell out of the image and the link died on the first
/// reference to one.
fn reachable_from(
    objects: &[Object],
    entry: &str,
    optional_roots: &[&str],
    entries: TableEntries,
) -> BTreeSet<String> {
    // Include local definitions too. The trim keeps local functions by
    // name, so the walk must follow their calls in every archive member.
    let mut defs: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
    for (oi, obj) in objects.iter().enumerate() {
        for (si, s) in obj.symbols.iter().enumerate() {
            if s.defined && !s.name.is_empty() {
                defs.entry(s.name.as_str()).or_default().push((oi, si));
            }
        }
    }
    let is_function = |name: &str| {
        defs.get(name).is_some_and(|sites| {
            sites.iter().any(|&(oi, si)| objects[oi].symbols[si].kind == SymbolType::Func)
        })
    };
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = Vec::new();
    stack.push(String::from(entry));
    stack.extend(optional_roots.iter().map(|root| String::from(*root)));
    let section_maps: Vec<Vec<Option<usize>>> = objects.iter().map(sections_of_symbols).collect();
    for (oi, obj) in objects.iter().enumerate() {
        for (si, s) in obj.symbols.iter().enumerate() {
            if s.defined
                && s.size > 0
                && !s.name.is_empty()
                && kept_regardless(obj, &section_maps[oi], si)
            {
                stack.push(s.name.clone());
            }
        }
    }
    for obj in objects {
        if !resolves_against_its_own_layout(obj) {
            continue;
        }
        for s in &obj.symbols {
            if s.defined && !s.name.is_empty() {
                stack.push(s.name.clone());
            }
        }
    }
    for obj in objects {
        for r in obj.data_relocations.iter().filter(|r| keeps_its_target(obj.machine, r.kind)) {
            if let Some(target) = obj.symbols.get(r.symbol as usize)
                && !target.name.is_empty()
            {
                stack.push(target.name.clone());
            }
        }
    }
    let mut slots = Slots::new(objects);
    let mut set_aside: BTreeMap<TableEntry, Vec<(String, String)>> = BTreeMap::new();
    let mut rooted: BTreeSet<(usize, usize)> = BTreeSet::new();
    while let Some(name) = stack.pop().or_else(|| {
        root_retained_sections(objects, &section_maps, &reachable, &mut rooted, &mut stack);
        stack.pop()
    }) {
        if !reachable.insert(name.clone()) {
            continue;
        }
        // The native caller of Main waits for foreground workers. Keep it
        // with Thread.Start even when the link also trims the archive.
        if name == THREAD_START
            && defs.contains_key(MANAGED_ENTRY)
            && defs.contains_key(THREAD_MAIN)
        {
            stack.push(String::from(THREAD_MAIN));
        }
        // The managed objects can be trimmed before pulling the scheduler
        // from the archive. The program supplies this wrapper only when a
        // handler can have a filter. A finalizer also has its own stack.
        if matches!(name.as_str(), THREAD_START | START_FINALIZERS)
            && defs.contains_key(FILTER_SWITCH)
        {
            stack.push(String::from(FILTER_SWITCH));
        }
        let mut finalizers = slots.finalizers_of(&name).peekable();
        if finalizers.peek().is_some() && defs.contains_key(MANAGED_ENTRY) {
            stack.push(String::from(START_FINALIZERS));
            stack.push(String::from(REGISTER_ALLOCATION));
        }
        stack.extend(finalizers.map(String::from));
        for key in slots.keep_caller(&name, set_aside.keys().copied()) {
            for (descriptor, method) in set_aside.remove(&key).unwrap_or_default() {
                if slots.live(&descriptor, key) {
                    stack.push(method);
                } else {
                    set_aside.entry(key).or_default().push((descriptor, method));
                }
            }
        }
        let Some(sites) = defs.get(name.as_str()) else {
            continue;
        };
        for &(oi, si) in sites {
            let obj = &objects[oi];
            let sym = &obj.symbols[si];
            if sym.bss || sym.data || sym.section.is_some() {
                continue;
            }
            let start = symbol_offset(obj, sym);
            let end = start + sym.size;
            let descriptor = sym.name.starts_with(TYPE_DESC_PREFIX);
            for r in obj.relocations.iter().filter(|r| keeps_its_target(obj.machine, r.kind)) {
                if r.offset >= start && r.offset < end {
                    if let Some(target) = obj.symbols.get(r.symbol as usize) {
                        if descriptor && is_function(&target.name) {
                            if entries == TableEntries::Ignored {
                                continue;
                            }
                            if let Err(key) = slots.follows(obj, &sym.name, r, &target.name) {
                                set_aside
                                    .entry(key)
                                    .or_default()
                                    .push((sym.name.clone(), target.name.clone()));
                                continue;
                            }
                        }
                        stack.push(target.name.clone());
                    }
                }
            }
        }
    }
    reachable
}

/// Pushes onto `stack` every name a section newly kept whole carries -- each global symbol in it, and
/// each named target of a relocation in it, including those of the nameless pool entries between its
/// symbols -- and records each such section in `rooted`, so it is rooted once. A section kept whole
/// carries all of that into the image, so the walk has to follow it: the "keep and root are one set"
/// rule [`kept_regardless`] states, at section granularity.
///
/// The section's own locals are not pushed. The trim keeps them with the section, every relocation
/// in their bytes is followed here, and their names would only reach the locals of other objects that
/// share them (see [`retained_sections`]).
fn root_retained_sections(
    objects: &[Object],
    section_maps: &[Vec<Option<usize>>],
    reachable: &BTreeSet<String>,
    rooted: &mut BTreeSet<(usize, usize)>,
    stack: &mut Vec<String>,
) {
    for (oi, obj) in objects.iter().enumerate() {
        for section in retained_sections(obj, &section_maps[oi], reachable) {
            if !rooted.insert((oi, section)) {
                continue;
            }
            let span = &obj.input_sections[section];
            for &si in &span.symbols {
                let s = &obj.symbols[si as usize];
                if s.defined
                    && s.binding != Binding::Local
                    && !s.name.is_empty()
                    && !reachable.contains(&s.name)
                {
                    stack.push(s.name.clone());
                }
            }
            for r in obj.relocations.iter().filter(|r| {
                r.offset >= span.offset
                    && r.offset < span.offset + span.size
                    && keeps_its_target(obj.machine, r.kind)
            }) {
                if let Some(target) = obj.symbols.get(r.symbol as usize)
                    && !target.name.is_empty()
                    && !reachable.contains(&target.name)
                {
                    stack.push(target.name.clone());
                }
            }
        }
    }
}

/// Whether a relocation of `kind` KEEPS its target in a dead-stripped link. Every kind does except
/// the one word that names its target without keeping it, `R_LAMELLA_ABS32_IF_KEPT`: the
/// reachability walk never follows it, and the link writes it as 0 when nothing else kept its target
/// (see [`apply_relocation`]).
fn keeps_its_target(machine: Machine, kind: u32) -> bool {
    !matches!(
        (machine, kind),
        (Machine::Arm, arm::R_LAMELLA_ABS32_IF_KEPT) | (Machine::RiscV, riscv::R_LAMELLA_ABS32_IF_KEPT)
    )
}

/// Whether [`trim_object`] keeps this symbol WITHOUT asking whether anything reaches it.
///
/// **ANYTHING KEPT REGARDLESS MUST ALSO BE A REACHABILITY ROOT, AND THAT IS WHY THIS IS ONE
/// FUNCTION RATHER THAN A CONDITION WRITTEN TWICE.** A symbol the trim keeps carries its
/// relocations with it; if the walk never followed them, their targets can be dropped and the kept
/// symbol is left pointing at nothing -- an undefined-symbol link error whose cause is two passes
/// disagreeing about the same rule.
///
/// **This bug class has now appeared three times in this one function**: once for type descriptors
/// (fixed by excluding them here), once for stack-map records (fixed by tying them to their
/// function), and once for a string literal blob, whose relocation to `System.String`'s descriptor
/// was never followed because the blob was KEPT without ever being REACHED. The first two were fixed
/// by narrowing what is kept. The general statement is the other way round: **keep and root are the
/// same set**, so [`garbage_collect`] seeds the walk from this predicate instead of restating it.
fn kept_regardless(obj: &Object, sections: &[Option<usize>], i: usize) -> bool {
    let s = &obj.symbols[i];
    if s.name.starts_with(STACKMAP_RECORD_PREFIX) || s.name.starts_with(STACKMAP_TYPE_STATICS_PREFIX) {
        return false;
    }
    // A shared literal has its own extent, including the header that
    // refers to the string descriptor. Follow the uses from live methods.
    if s.binding == Binding::Local && s.name.starts_with(lamella_elf::LOCAL_LITERAL_PREFIX) {
        return false;
    }
    if !s.bss
        && sections
            .get(i)
            .copied()
            .flatten()
            .is_some_and(|section| !obj.input_sections[section].executable)
    {
        return false;
    }
    s.kind != SymbolType::Func
        && !s.name.starts_with(TYPE_DESC_PREFIX)
        && !s.name.starts_with(lamella_elf::CONSTANT_DATA_PREFIX)
}

/// The value written in place of a relocation in a carried section whose target was dead-stripped
/// -- the TOMBSTONE -- for a section named `section`.
///
/// **ALL ONES, EXCEPT WHERE ALL ONES ALREADY MEANS SOMETHING.** A tombstone has to be an address no
/// reader can take for code. Zero is not one on these targets: a Nordic image is linked at address
/// zero, so a line-table row or a subprogram whose target is gone would land on live code and name
/// the wrong function. All ones lies past every executable range, and it is the value DWARF readers
/// already treat as "no address". The exceptions are the DWARF 4 range and location lists,
/// `.debug_ranges` and `.debug_loc`: there a first word of all ones selects a new base address and
/// a zero pair ends the list, so a dead entry gets 1 -- a pair whose begin equals its end, which is
/// empty and is still a pair. This is the rule LLD applies to non-allocated debug sections, taking
/// all ones where LLD's default still takes zero for hosted images that never load at zero.
fn carried_tombstone(section: &str) -> u32 {
    match section {
        ".debug_ranges" | ".debug_loc" => 1,
        _ => u32::MAX,
    }
}

/// Rebuilds `obj` keeping the symbols the walk reached, the data kept regardless of reachability, and
/// every input section kept whole, re-laid-out. A referenced symbol not among the kept ones stays an
/// undefined extern (the linker resolves it, or errors if genuinely missing).
///
/// **A SECTION KEPT WHOLE IS COPIED AS ONE SPAN** ([`retained_sections`]): every byte of it, every
/// symbol in it -- a nameless section symbol and a label of size zero included -- and every
/// relocation in it, so an offset into it carried in an addend, implicit or explicit, still lands on
/// the same byte. Each copied span keeps its start's residue modulo its section's alignment, a word
/// at least, so an aligned constant inside it stays aligned. A relocation's target is found by its
/// INDEX in the original table, never by name: several nameless section symbols share the empty
/// name.
fn trim_object(obj: &Object, reachable: &BTreeSet<String>, aliases: &BTreeSet<&str>) -> Object {
    let sections = sections_of_symbols(obj);
    let retained = retained_sections(obj, &sections, reachable);
    let in_retained = |i: usize| sections[i].is_some_and(|section| retained.contains(&section));
    let kept: Vec<usize> = (0..obj.symbols.len())
        .filter(|&i| {
            let s = &obj.symbols[i];
            if !s.defined || s.section.is_some() {
                return false;
            }
            if s.bss || s.data || in_retained(i) {
                return true;
            }
            if s.size == 0 || s.name.is_empty() {
                return false;
            }
            if let Some(func) = s.name.strip_prefix(STACKMAP_RECORD_PREFIX) {
                return reachable.contains(func);
            }
            if let Some(of) = s.name.strip_prefix(STACKMAP_TYPE_STATICS_PREFIX) {
                return reachable.contains(&alloc::format!("{TYPE_STATICS_PREFIX}{of}"));
            }
            reachable.contains(&s.name) || kept_regardless(obj, &sections, i)
        })
        .collect();

    let align_of = |section: Option<usize>| {
        section.map_or(4, |section| obj.input_sections[section].align.max(4))
    };
    let mut spans: Vec<(u32, u32, u32)> = retained
        .iter()
        .filter(|&&i| obj.input_sections[i].size > 0)
        .map(|&i| {
            let section = &obj.input_sections[i];
            (
                section.offset,
                section.offset + section.size,
                align_of(Some(i)),
            )
        })
        .collect();
    for &i in &kept {
        let s = &obj.symbols[i];
        if !s.bss && !s.data && !in_retained(i) {
            let start = symbol_offset(obj, s);
            spans.push((start, start + s.size, align_of(sections[i])));
        }
    }
    spans.sort_unstable();
    let mut merged: Vec<(u32, u32, u32)> = Vec::new();
    for (start, end, align) in spans {
        match merged.last_mut() {
            Some(last) if start < last.1 => {
                last.1 = last.1.max(end);
                last.2 = last.2.max(align);
            }
            _ => merged.push((start, end, align)),
        }
    }
    let mut text: Vec<u8> = Vec::new();
    let mut ranges: Vec<(u32, u32, u32)> = Vec::new();
    for (start, end, align) in merged {
        let Some(bytes) = obj.text.get(start as usize..end as usize) else {
            continue;
        };
        while text.len() as u32 % align != start % align {
            text.push(0);
        }
        ranges.push((start, end, text.len() as u32));
        text.extend_from_slice(bytes);
    }
    let mut empty: BTreeMap<usize, u32> = BTreeMap::new();
    for &i in &retained {
        let section = &obj.input_sections[i];
        if section.size == 0 {
            let align = align_of(Some(i));
            while text.len() as u32 % align != section.offset % align {
                text.push(0);
            }
            empty.insert(i, text.len() as u32);
        }
    }

    let mut symbols: Vec<lamella_elf::ParsedSymbol> = Vec::new();
    symbols.push(lamella_elf::ParsedSymbol {
        name: String::new(),
        value: 0,
        size: 0,
        binding: Binding::Local,
        kind: SymbolType::NoType,
        defined: false,
        section: None,
        bss: false,
        data: false,
    });
    let mut mapped: Vec<Option<u32>> = alloc::vec![None; obj.symbols.len()];
    for &i in &kept {
        let s = &obj.symbols[i];
        let value = if s.bss || s.data {
            Some(s.value)
        } else {
            let old = symbol_offset(obj, s);
            let moved = sections[i]
                .and_then(|section| {
                    empty
                        .get(&section)
                        .map(|&at| at + old - obj.input_sections[section].offset)
                })
                .or_else(|| remap_text_offset(&ranges, old))
                .or_else(|| {
                    let section = &obj.input_sections[sections[i]?];
                    let end = section.offset + section.size;
                    (old == end && end > section.offset)
                        .then(|| remap_text_offset(&ranges, end - 1).map(|at| at + 1))
                        .flatten()
                });
            moved.map(|at| at | (s.value - old))
        };
        let Some(value) = value else {
            continue;
        };
        mapped[i] = Some(symbols.len() as u32);
        symbols.push(lamella_elf::ParsedSymbol {
            value,
            ..s.clone()
        });
    }

    let mut externs: BTreeMap<String, u32> = BTreeMap::new();
    let mut relocations: Vec<ParsedRelocation> = Vec::new();
    for r in &obj.relocations {
        let Some(offset) = remap_text_offset(&ranges, r.offset) else {
            continue;
        };
        let Some(symbol) = kept_or_extern(obj, r.symbol, &mapped, &mut externs, &mut symbols)
        else {
            continue;
        };
        relocations.push(ParsedRelocation {
            offset,
            symbol,
            ..*r
        });
    }
    let mut data_relocations: Vec<ParsedRelocation> = Vec::new();
    for r in &obj.data_relocations {
        let Some(symbol) = kept_or_extern(obj, r.symbol, &mapped, &mut externs, &mut symbols)
        else {
            continue;
        };
        data_relocations.push(ParsedRelocation { symbol, ..*r });
    }

    let mut debug_index_of: BTreeMap<u32, u32> = BTreeMap::new();
    let mut sections_out = obj.sections.clone();
    for sec in &mut sections_out {
        let mut kept_relocs: Vec<ParsedRelocation> = Vec::new();
        for r in &sec.relocations {
            let Some(target) = obj.symbols.get(r.symbol as usize) else {
                continue;
            };
            let remapped = match target.section {
                Some(_) => Some((target.value, target.section)),
                None if target.defined && !target.bss && !target.data => {
                    let old = symbol_offset(obj, target);
                    remap_text_offset(&ranges, old).map(|v| (v | (target.value - old), None))
                }
                // A debug reference to a discarded copy follows the
                // surviving definition only if code or data kept it.
                None if !target.defined && target.name.starts_with(TYPE_DESC_PREFIX)
                    && !reachable.contains(&target.name) => None,
                None => Some((target.value, None)),
            };
            let Some((value, section)) = remapped else {
                if let Some(slot) = sec
                    .data
                    .get_mut(r.offset as usize..r.offset as usize + 4)
                {
                    slot.copy_from_slice(&carried_tombstone(&sec.name).to_le_bytes());
                }
                continue;
            };
            let idx = *debug_index_of.entry(r.symbol).or_insert_with(|| {
                symbols.push(lamella_elf::ParsedSymbol {
                    name: target.name.clone(),
                    value,
                    size: if target.defined { 0 } else { target.size },
                    binding: match target.defined {
                        true => Binding::Local,
                        false => Binding::Global,
                    },
                    kind: target.kind,
                    defined: target.defined,
                    section,
                    bss: target.bss,
                    data: target.data,
                });
                symbols.len() as u32 - 1
            });
            kept_relocs.push(ParsedRelocation {
                symbol: idx,
                ..*r
            });
        }
        sec.relocations = kept_relocs;
    }

    for s in obj.symbols.iter().filter(|s| {
        is_record(&s.name) || s.name == lamella_elf::EH_OBJECT_RECORD
    }) {
        let caller_kept = lamella_elf::dispatch::dispatch_record(&s.name)
            .map(|(_, caller)| caller)
            .or_else(|| exception_escape_record(&s.name))
            .or_else(|| allocation_caller(&s.name))
            .is_none_or(|caller| reachable.contains(caller) || aliases.contains(caller));
        if caller_kept {
            symbols.push(lamella_elf::ParsedSymbol {
                value: 0,
                ..s.clone()
            });
        }
    }

    let mut input_sections: Vec<lamella_elf::InputSection> = Vec::new();
    for (i, section) in obj.input_sections.iter().enumerate() {
        let members = |lo: u32, hi: u32, at_end: bool| -> Vec<u32> {
            section
                .symbols
                .iter()
                .filter_map(|&si| {
                    let s = &obj.symbols[si as usize];
                    let old = symbol_offset(obj, s);
                    let inside = (old >= lo && old < hi) || (at_end && old == hi);
                    inside.then(|| mapped[si as usize]).flatten()
                })
                .collect()
        };
        if let Some(&at) = empty.get(&i) {
            input_sections.push(lamella_elf::InputSection {
                offset: at,
                symbols: members(section.offset, section.offset, true),
                ..section.clone()
            });
            continue;
        }
        for &(start, end, new_start) in &ranges {
            let lo = start.max(section.offset);
            let hi = end.min(section.offset + section.size);
            if lo >= hi {
                continue;
            }
            input_sections.push(lamella_elf::InputSection {
                name: section.name.clone(),
                offset: new_start + (lo - start),
                size: hi - lo,
                executable: section.executable,
                align: section.align,
                symbols: members(
                    lo,
                    hi,
                    retained.contains(&i) && hi == section.offset + section.size,
                ),
            });
        }
    }

    Object {
        machine: obj.machine,
        text,
        text_align: obj.text_align.max(4),
        symbols,
        relocations,
        sections: sections_out,
        bss_len: obj.bss_len,
        bss_align: obj.bss_align,
        input_sections,
        data: obj.data.clone(),
        data_align: obj.data_align,
        data_relocations,
        data_sections: obj
            .data_sections
            .iter()
            .map(|section| lamella_elf::InputSection {
                symbols: section
                    .symbols
                    .iter()
                    .filter_map(|&si| mapped[si as usize])
                    .collect(),
                ..section.clone()
            })
            .collect(),
    }
}

/// The index, in a rebuilt symbol table, of `obj`'s symbol `index`: its kept copy when [`trim_object`]
/// kept it, and otherwise an undefined reference to its name, added to `symbols` once per name.
/// `None` for an index past the end of `obj`'s table.
fn kept_or_extern(
    obj: &Object,
    index: u32,
    mapped: &[Option<u32>],
    externs: &mut BTreeMap<String, u32>,
    symbols: &mut Vec<lamella_elf::ParsedSymbol>,
) -> Option<u32> {
    let target = obj.symbols.get(index as usize)?;
    if let Some(kept) = mapped[index as usize] {
        return Some(kept);
    }
    Some(*externs.entry(target.name.clone()).or_insert_with(|| {
        symbols.push(lamella_elf::ParsedSymbol {
            name: target.name.clone(),
            value: 0,
            size: target.size,
            binding: Binding::Global,
            kind: target.kind,
            defined: false,
            section: None,
            bss: false,
            data: false,
        });
        symbols.len() as u32 - 1
    }))
}

/// Maps a pre-trim `.text` offset to its post-trim one, or `None` if the byte was dropped. `ranges`
/// holds `(old_start, old_end, new_start)` for each span [`trim_object`] copied; the spans are
/// disjoint, so at most one holds the offset.
fn remap_text_offset(ranges: &[(u32, u32, u32)], old: u32) -> Option<u32> {
    ranges
        .iter()
        .find(|(a, b, _)| old >= *a && old < *b)
        .map(|(a, _, new_start)| new_start + (old - a))
}

fn link_with_base(
    objects: &[Object],
    entry: &str,
    text_base: Option<u32>,
    residents: &[(&str, u32)],
) -> Result<LinkedImage, LinkError> {
    link_with_base_ram(
        objects,
        entry,
        text_base,
        residents,
        None,
        DataInit::Refused,
    )
}

/// What a linked image's startup does with its objects' initialized RAM data
/// ([`lamella_elf::Object::data`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DataInit {
    /// It copies none, so a link of an object that carries any is refused
    /// ([`LinkError::InitializedDataNotCopied`]).
    Refused,
    /// It copies the data run from [`DATA_LOAD_SYMBOL`] to [`DATA_START_SYMBOL`] before any code
    /// reads it.
    Copied,
}

fn link_with_base_ram(
    objects: &[Object],
    entry: &str,
    text_base: Option<u32>,
    residents: &[(&str, u32)],
    ram: Option<(u32, u32)>,
    data_init: DataInit,
) -> Result<LinkedImage, LinkError> {
    // A link without dead stripping also needs the same descriptor
    // for allocations, array elements and the finalizer table.
    let selected = descriptor_copies::select(objects);
    let objects = selected.as_ref();
    let table = finalizer_table_object(objects)?;
    let has_main = objects.iter().any(|o| defines(o, MANAGED_ENTRY));
    let register = has_main && table.is_some();
    // An untrimmed archive member can contain other scheduler helpers too.
    // Require a caller of Thread.Start as well as the runtime's wrapper.
    let threaded = has_main
        && objects.iter().any(|o| defines(o, THREAD_MAIN))
        && objects
            .iter()
            .flat_map(|o| &o.symbols)
            .any(|s| !s.defined && s.name == THREAD_START);
    let synthetic: Vec<Object> = stackmap_table_object(objects)
        .into_iter()
        .chain(gcmap_blob_object(objects))
        .chain(table)
        .collect();
    if !synthetic.is_empty() || threaded {
        let mut with_synthetic: Vec<Object> = objects.to_vec();
        // The finalizer service must install its scheduler before Main.
        // Its initializer becomes the caller that waits for the workers.
        let entry = if register {
            bind_finalizers(&mut with_synthetic)?;
            if threaded {
                bind_main(&mut with_synthetic, START_FINALIZERS, THREAD_MAIN)?;
            }
            bind_main(&mut with_synthetic, entry, START_FINALIZERS)?
        } else if threaded {
            bind_main(&mut with_synthetic, entry, THREAD_MAIN)?
        } else {
            entry
        };
        if threaded || register {
            bind_worker_calls(&mut with_synthetic);
        }
        with_synthetic.extend(synthetic);
        return link_with_base_inner(&with_synthetic, entry, text_base, residents, ram, data_init);
    }
    link_with_base_inner(objects, entry, text_base, residents, ram, data_init)
}

/// One function's contribution to the return-address stack map, as the backend's `.lamella_gcmap`
/// fragment carries it: the owning function's symbol name, and each safepoint as its return address
/// RELATIVE TO that function plus the entry's opaque tail.
///
/// The tail is never interpreted here. `lamella-elf`'s section note says why: one encoder writes an
/// entry's shape and one collector reads it, and a linker that parsed it would be a third party to
/// drift from.
#[derive(Debug, Clone)]
struct GcMapFragment {
    function: String,
    entries: Vec<(u32, Vec<u8>)>,
}

/// Reads a `u32` at `at`, or `None` past the end.
fn rd32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Every `.lamella_gcmap` fragment in `objects`, in object order. A malformed or truncated fragment
/// ENDS that section's parse rather than being skipped: the format is self-delimiting, so a bad
/// length means every following offset is meaningless, and silently resyncing would emit a map with
/// plausible entries at wrong addresses.
fn gcmap_fragments(objects: &[Object]) -> Vec<GcMapFragment> {
    let mut out = Vec::new();
    for obj in objects {
        for sec in obj
            .sections
            .iter()
            .filter(|s| s.name == STACKMAP_GCMAP_SECTION)
        {
            let data = &sec.data;
            let mut at = 0usize;
            while at < data.len() {
                let Some(name_len) = rd32(data, at) else { break };
                let name_at = at + 4;
                let Some(name) = data
                    .get(name_at..name_at + name_len as usize)
                    .and_then(|b| core::str::from_utf8(b).ok())
                else {
                    break;
                };
                at = (name_at + name_len as usize).next_multiple_of(4);
                let Some(count) = rd32(data, at) else { break };
                at += 4;
                let mut entries = Vec::with_capacity(count as usize);
                let mut truncated = false;
                for _ in 0..count {
                    let (Some(rel_pc), Some(tail_len)) = (rd32(data, at), rd32(data, at + 4)) else {
                        truncated = true;
                        break;
                    };
                    let tail_at = at + 8;
                    let Some(tail) = data.get(tail_at..tail_at + tail_len as usize) else {
                        truncated = true;
                        break;
                    };
                    entries.push((rel_pc, tail.to_vec()));
                    at = (tail_at + tail_len as usize).next_multiple_of(4);
                }
                out.push(GcMapFragment {
                    function: String::from(name),
                    entries,
                });
                if truncated {
                    break;
                }
            }
        }
    }
    out
}

/// The set of function names a fragment can still resolve against -- every non-local symbol DEFINED
/// somewhere in `objects`. A dead-stripped function leaves no definition, which is exactly how a
/// fragment for it is dropped: no keep-rule, no name convention, just the absence of a symbol.
fn defined_names(objects: &[Object]) -> BTreeSet<String> {
    objects
        .iter()
        .flat_map(|o| &o.symbols)
        .filter(|s| s.defined && !s.name.is_empty() && s.binding != Binding::Local)
        .map(|s| s.name.clone())
        .collect()
}

/// The synthetic object RESERVING the return-address stack map, or `None` when no object carries
/// fragments. The bytes are zero here and written by `fill_gcmap_blob` once layout has fixed every
/// address; only the SIZE has to be right this early, and it is knowable because which functions
/// survive is a question about symbol existence rather than about addresses.
fn gcmap_blob_object(objects: &[Object]) -> Option<Object> {
    let machine = objects.first()?.machine;
    let fragments = gcmap_fragments(objects);
    if fragments.is_empty() {
        return None;
    }
    let live = defined_names(objects);
    let size: usize = 4 + fragments
        .iter()
        .filter(|f| live.contains(&f.function))
        .flat_map(|f| &f.entries)
        .map(|(_, tail)| 4 + tail.len())
        .sum::<usize>();
    Some(Object {
        machine,
        text: alloc::vec![0u8; size],
        text_align: 4,
        bss_len: 0,
        bss_align: 1,
        input_sections: Vec::new(),
        data: Vec::new(),
        data_align: 1,
        data_relocations: Vec::new(),
        data_sections: Vec::new(),
        symbols: alloc::vec![
            lamella_elf::ParsedSymbol {
                name: String::new(),
                value: 0,
                size: 0,
                binding: Binding::Local,
                kind: SymbolType::NoType,
                defined: false,
                section: None,
                bss: false,
                data: false,
            },
            lamella_elf::ParsedSymbol {
                name: String::from(STACKMAP_BLOB_SYMBOL),
                value: 0,
                size: size as u32,
                binding: Binding::Global,
                kind: SymbolType::NoType,
                defined: true,
                section: None,
                bss: false,
                data: false,
            },
        ],
        relocations: Vec::new(),
        sections: Vec::new(),
    })
}

/// Writes the return-address stack map into the space [`gcmap_blob_object`] reserved: each surviving
/// safepoint as `u32 key` (the function's linked image offset plus the fragment's relative pc, which
/// is exactly `runtime_return_addr - __lamella_text_base`) followed by its tail verbatim, sorted by
/// key for the collector's binary search, behind a `u32 count`.
///
/// The result is byte-for-byte the format the GC ABI defines and
/// `arm32::StackMaps::encode` still writes on the flat path. What moved is WHERE it is built, and
/// therefore whether the addresses in it are true after a dead-strip.
fn fill_gcmap_blob(text: &mut [u8], objects: &[Object], defined: &[Defined]) {
    let Some((blob_at, _)) = resolve_sym(defined, STACKMAP_BLOB_SYMBOL) else {
        return;
    };
    let live = defined_names(objects);
    let mut rows: Vec<(u32, Vec<u8>)> = Vec::new();
    for fragment in gcmap_fragments(objects) {
        if !live.contains(&fragment.function) {
            continue;
        }
        let Some((func_at, _)) = resolve_sym(defined, &fragment.function) else {
            continue;
        };
        for (rel_pc, tail) in fragment.entries {
            rows.push((func_at + rel_pc, tail));
        }
    }
    rows.sort_by_key(|(key, _)| *key);
    let mut out = Vec::with_capacity(4 + rows.iter().map(|(_, t)| 4 + t.len()).sum::<usize>());
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for (key, tail) in &rows {
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(tail);
    }
    let at = blob_at as usize;
    if let Some(slot) = text.get_mut(at..at + out.len()) {
        slot.copy_from_slice(&out);
    }
}

fn allocation_caller(name: &str) -> Option<&str> {
    finalizer_record(name)
        .map(|(_, _, caller)| caller)
        .or_else(|| dynamic_alloc_record(name))
}

/// The runtime gives a scheduler entry point a second definition with
/// this prefix when it needs different code to handle a private place.
fn service_exports(objects: &[Object]) -> BTreeSet<String> {
    objects
        .iter()
        .flat_map(|o| &o.symbols)
        .filter(|s| s.defined && s.binding != Binding::Local && s.kind == SymbolType::Func)
        .filter_map(|s| s.name.strip_prefix(SERVICE_PREFIX))
        .filter(|name| name.starts_with("lamella_") || matches!(*name, WORKER_SWITCH | WORKER_DOUBLE))
        .map(String::from)
        .collect()
}

/// Give the service entry points their public names. Imports from managed
/// code and calls between service functions then reach the same scheduler.
/// Each relocation to a definition in its own object keeps its symbol index.
fn select_scheduler(objects: &mut [Object], replacements: &BTreeSet<String>) {
    for s in objects.iter_mut().flat_map(|o| &mut o.symbols) {
        if s.binding == Binding::Local {
            continue;
        }
        if let Some(name) = s.name.strip_prefix(SERVICE_PREFIX)
            && replacements.contains(name)
        {
            s.name = String::from(name);
        } else if s.defined && replacements.contains(&s.name) {
            s.name.insert_str(0, "__ordinary_");
        }
    }
}

/// Use the private scheduler and register finalizable allocations.
fn bind_finalizers(objects: &mut [Object]) -> Result<(), LinkError> {
    // An untrimmed link reaches this point without a reachability walk.
    let replacements = service_exports(objects);
    if !replacements.is_empty() {
        select_scheduler(objects, &replacements);
    }
    for name in [START_FINALIZERS, REGISTER_ALLOCATION] {
        if !objects.iter().any(|o| defines(o, name)) {
            return Err(LinkError::UndefinedSymbol(String::from(name)));
        }
    }
    for obj in objects {
        let callers: BTreeSet<_> = obj
            .symbols
            .iter()
            .filter_map(|s| allocation_caller(&s.name).map(String::from))
            .collect();
        if !callers.is_empty() {
            // A function can also create ordinary objects. The wrapper
            // checks each descriptor before registering the result.
            redirect_calls(obj, &callers, "lamella_gc_alloc", REGISTER_ALLOCATION);
        }
    }
    Ok(())
}

/// Boot code either calls the linked entry directly or imports Main from
/// a native startup object. Only that call goes through the wrapper. The
/// runtime and any managed callers must still reach the original body.
fn bind_main<'a>(
    objects: &mut [Object],
    entry: &'a str,
    wrapper: &'static str,
) -> Result<&'a str, LinkError> {
    if entry == MANAGED_ENTRY {
        return Ok(wrapper);
    }
    let callers = BTreeSet::from([String::from(entry)]);
    let mut found = false;
    let mut redirected = false;
    for obj in objects.iter_mut().filter(|o| defines(o, entry)) {
        found = true;
        redirected |= redirect_calls(obj, &callers, MANAGED_ENTRY, wrapper);
    }
    if redirected {
        Ok(entry)
    } else if found {
        Err(LinkError::MissingFinalizerStartup(String::from(entry)))
    } else {
        Err(LinkError::MissingEntry(String::from(entry)))
    }
}

/// A single-threaded image can contain the switch and the formatter in
/// the same archive member as the allocator. Only the worker scheduler
/// needs the stack check and the call to the formatter on Main's stack.
/// Each wrapper must still be able to call the original function.
/// A second thread also has to wait for a type initializer that runs on
/// the first one. The program's own function for that case returns at once.
fn bind_worker_calls(objects: &mut [Object]) {
    // The filter wrapper saves the search on the outgoing thread's stack
    // and calls the checked switch. Only the latter calls the native switch.
    let filtered = objects.iter().any(|o| defines(o, FILTER_SWITCH));
    for (original, wrapper) in [
        ("lamella_thread_switch", WORKER_SWITCH),
        ("lamella_thread_switch_riscv", WORKER_SWITCH),
        ("lamella_double_to_string_impl", WORKER_DOUBLE),
        (RUNNING_INITIALIZER, INITIALIZER_WAIT),
    ] {
        if !objects.iter().any(|o| defines(o, wrapper)) {
            continue;
        }
        let target = if filtered && wrapper == WORKER_SWITCH { FILTER_SWITCH } else { wrapper };
        for obj in objects.iter_mut() {
            let body = obj.symbols.iter().find(|s| s.defined && s.name == wrapper).map(|s| {
                let start = symbol_offset(obj, s);
                start..start.saturating_add(s.size)
            });
            redirect_references(obj, original, target, |offset, _| {
                body.as_ref().is_none_or(|range| !range.contains(&offset))
            });
        }
    }
}

/// Change only the selected callers' relocations. The calls keep their
/// return addresses and the collector can use their original stack maps.
fn redirect_calls(
    obj: &mut Object,
    callers: &BTreeSet<String>,
    original: &str,
    replacement: &str,
) -> bool {
    let ranges = merged_spans(
        obj.symbols
            .iter()
            .filter(|s| {
                s.defined && s.kind == SymbolType::Func && callers.contains(s.name.as_str())
            })
            .map(|s| {
                let start = symbol_offset(obj, s);
                (start, start.saturating_add(s.size))
            })
            .collect(),
    );
    redirect_references(obj, original, replacement, |offset, defined| {
        let i = ranges.partition_point(|&(_, end)| end <= offset);
        !defined && i < ranges.len() && ranges[i].0 <= offset
    })
}

/// A native call and its target can be in the same object. In that case
/// the replacement needs an import, not a copy of the original definition.
fn redirect_references(
    obj: &mut Object,
    original: &str,
    replacement: &str,
    select: impl Fn(u32, bool) -> bool,
) -> bool {
    let mut redirected = false;
    for r in &mut obj.relocations {
        let Some(target) = obj.symbols.get(r.symbol as usize) else {
            continue;
        };
        if target.name == original && select(r.offset, target.defined) {
            r.symbol = obj.symbols.len() as u32;
            redirected = true;
        }
    }
    if redirected {
        obj.symbols.push(lamella_elf::ParsedSymbol {
            name: String::from(replacement),
            value: 0,
            size: 0,
            binding: Binding::Global,
            kind: SymbolType::NoType,
            defined: false,
            section: None,
            bss: false,
            data: false,
        });
    }
    redirected
}

/// Each surviving allocation names the method to run for its exact type.
/// Several callers can allocate the same type, and several types can inherit
/// the same method. The runtime looks up the method by the descriptor address
/// in the object header, so each descriptor needs just one pair of pointers.
fn finalizer_table_object(objects: &[Object]) -> Result<Option<Object>, LinkError> {
    let mut methods = BTreeMap::new();
    for (descriptor, method, _) in objects
        .iter()
        .flat_map(|obj| &obj.symbols)
        .filter_map(|s| finalizer_record(&s.name))
    {
        if methods
            .insert(descriptor, method)
            .is_some_and(|old| old != method)
        {
            return Err(LinkError::InvalidFinalizer(String::from(descriptor)));
        }
    }
    if methods.is_empty() {
        return Ok(None);
    }

    let mut pointers = Vec::with_capacity(2 * methods.len());
    for (descriptor, method) in methods {
        // The header relocation and the table share one definition.
        // The descriptor symbol starts at the vtable.
        // A slot's negative addend measures back from the descriptor words
        // to that slot, even if a derived class adds more slots.
        let (obj, symbol) = objects
            .iter()
            .flat_map(|obj| obj.symbols.iter().map(move |s| (obj, s)))
            .filter(|(_, s)| s.defined && s.binding != Binding::Local && s.name == descriptor)
            .min_by_key(|(_, s)| s.binding != Binding::Global)
            .ok_or_else(|| LinkError::UndefinedSymbol(String::from(descriptor)))?;
        let addend = obj.relocations.iter().find_map(|r| {
            let site = r.offset.checked_sub(symbol.value)?;
            if site >= symbol.size
                || r.offset % 4 != 0
                || !matches!(slots::table_entry(obj, r), Some(TableEntry::Slot(_)))
                || obj.symbols.get(r.symbol as usize)?.name != method
            {
                return None;
            }
            let words = site.checked_add(r.addend.unsigned_abs())?;
            let end = words.checked_add(4)?;
            if end > symbol.size || symbol.value.checked_add(end)? as usize > obj.text.len() {
                return None;
            }
            i32::try_from(words).ok()
        });
        let addend = addend.ok_or_else(|| LinkError::InvalidFinalizer(String::from(descriptor)))?;
        pointers.push((String::from(descriptor), addend));
        pointers.push((String::from(method), 0));
    }
    Ok(Some(pointer_table_object(
        objects[0].machine,
        "__lamella_finalizers",
        "__lamella_finalizers_end",
        pointers.len() / 2,
        pointers.into_iter(),
    )))
}

/// The stack-map pointer-table object over every record symbol in `objects` (see
/// [`link_with_base`]), or `None` when no object carries one. Weak duplicate definitions of a
/// record name resolve to one address at the link, so each name is tabled once.
fn stackmap_table_object(objects: &[Object]) -> Option<Object> {
    let machine = objects.first()?.machine;
    let mut names: Vec<String> = objects
        .iter()
        .flat_map(|o| &o.symbols)
        .filter(|s| {
            s.defined
                && (s.name.starts_with(STACKMAP_RECORD_PREFIX)
                    || s.name.starts_with(STACKMAP_STATICS_PREFIX)
                    || s.name.starts_with(STACKMAP_TYPE_STATICS_PREFIX))
        })
        .map(|s| s.name.clone())
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort();
    names.dedup();
    Some(pointer_table_object(
        machine,
        STACKMAP_START_SYMBOL,
        STACKMAP_END_SYMBOL,
        names.len(),
        names.into_iter().map(|name| (name, 0)),
    ))
}

/// The first word counts records. A stack map uses one pointer per record,
/// and a finalizer uses two. Absolute relocations supply the load address
/// and set the Thumb bit on function pointers where required.
fn pointer_table_object(
    machine: Machine,
    start: &str,
    end: &str,
    count: usize,
    pointers: impl ExactSizeIterator<Item = (String, i32)>,
) -> Object {
    let mut text = Vec::with_capacity(4 + 4 * pointers.len());
    text.extend_from_slice(&(count as u32).to_le_bytes());
    text.resize(4 + 4 * pointers.len(), 0);
    let abs32 = match machine {
        Machine::Arm => arm::R_ARM_ABS32,
        Machine::RiscV => riscv::R_RISCV_32,
    };
    let mut symbols: Vec<lamella_elf::ParsedSymbol> = Vec::new();
    symbols.push(lamella_elf::ParsedSymbol {
        name: String::new(),
        value: 0,
        size: 0,
        binding: Binding::Local,
        kind: SymbolType::NoType,
        defined: false,
        section: None,
        bss: false,
        data: false,
    });
    symbols.push(lamella_elf::ParsedSymbol {
        name: String::from(start),
        value: 0,
        size: text.len() as u32,
        binding: Binding::Global,
        kind: SymbolType::NoType,
        defined: true,
        section: None,
        bss: false,
        data: false,
    });
    symbols.push(lamella_elf::ParsedSymbol {
        name: String::from(end),
        value: text.len() as u32,
        size: 0,
        binding: Binding::Global,
        kind: SymbolType::NoType,
        defined: true,
        section: None,
        bss: false,
        data: false,
    });
    let mut relocations: Vec<ParsedRelocation> = Vec::with_capacity(pointers.len());
    for (i, (name, addend)) in pointers.enumerate() {
        relocations.push(ParsedRelocation {
            offset: 4 + 4 * i as u32,
            symbol: symbols.len() as u32,
            kind: abs32,
            addend,
            implicit_addend: false,
        });
        symbols.push(lamella_elf::ParsedSymbol {
            name,
            value: 0,
            size: 0,
            binding: Binding::Global,
            kind: SymbolType::NoType,
            defined: false,
            section: None,
            bss: false,
            data: false,
        });
    }
    Object {
        machine,
        text,
        text_align: 4,
        symbols,
        relocations,
        sections: Vec::new(),
        bss_len: 0,
        bss_align: 1,
        input_sections: Vec::new(),
        data: Vec::new(),
        data_align: 1,
        data_relocations: Vec::new(),
        data_sections: Vec::new(),
    }
}

fn link_with_base_inner(
    objects: &[Object],
    entry: &str,
    text_base: Option<u32>,
    residents: &[(&str, u32)],
    ram: Option<(u32, u32)>,
    data_init: DataInit,
) -> Result<LinkedImage, LinkError> {
    let machine = link_machine(objects)?;

    if data_init == DataInit::Refused
        && let Some(obj) = objects.iter().find(|o| !o.data.is_empty())
    {
        return Err(LinkError::InitializedDataNotCopied(
            obj.data_sections
                .first()
                .map_or_else(String::new, |s| s.name.clone()),
        ));
    }

    let mut text: Vec<u8> = Vec::new();
    let mut bases: Vec<u32> = Vec::with_capacity(objects.len());
    for obj in objects {
        align_to(&mut text, obj.text_align);
        bases.push(text.len() as u32);
        text.extend_from_slice(&obj.text);
    }

    let mut bss_run: Vec<u32> = Vec::with_capacity(objects.len());
    let mut bss_total = 0u32;
    let mut bss_align = 1u32;
    for obj in objects {
        if obj.bss_len == 0 {
            bss_run.push(0);
            continue;
        }
        bss_align = bss_align.max(obj.bss_align);
        bss_total = bss_total.next_multiple_of(obj.bss_align);
        bss_run.push(bss_total);
        bss_total += obj.bss_len;
    }

    let mut data_run: Vec<u32> = Vec::with_capacity(objects.len());
    let mut data_total = 0u32;
    let mut data_align = 4u32;
    for obj in objects {
        if obj.data.is_empty() {
            data_run.push(0);
            continue;
        }
        data_align = data_align.max(obj.data_align);
        data_total = data_total.next_multiple_of(obj.data_align.max(1));
        data_run.push(data_total);
        data_total += obj.data.len() as u32;
    }
    let data_total = data_total.next_multiple_of(4);

    let mut defined: Vec<Defined> = Vec::new();
    let mut strong: BTreeSet<String> = BTreeSet::new();
    let mut bss_globals: Vec<(String, usize, u32)> = Vec::new();
    let mut data_globals: Vec<(String, usize, u32, bool)> = Vec::new();
    for (oi, obj) in objects.iter().enumerate() {
        for sym in &obj.symbols {
            if !sym.defined || sym.name.is_empty() || sym.binding == Binding::Local {
                continue;
            }
            if sym.bss {
                bss_globals.push((sym.name.clone(), oi, sym.value));
                continue;
            }
            if sym.data {
                let (value, thumb) = symbol_target(machine, sym);
                data_globals.push((sym.name.clone(), oi, value, thumb));
                continue;
            }
            let (value, thumb) = symbol_target(machine, sym);
            let addr = bases[oi] + value;
            match defined.iter().position(|(n, _, _)| *n == sym.name) {
                Some(pos) => {
                    if sym.binding == Binding::Global {
                        if strong.contains(&sym.name) {
                            return Err(LinkError::DuplicateSymbol(sym.name.clone()));
                        }
                        defined[pos] = (sym.name.clone(), addr, thumb);
                        strong.insert(sym.name.clone());
                    }
                }
                None => {
                    defined.push((sym.name.clone(), addr, thumb));
                    if sym.binding == Binding::Global {
                        strong.insert(sym.name.clone());
                    }
                }
            }
        }
    }

    if objects
        .iter()
        .any(|o| o.sections.iter().any(|s| s.name == STACKMAP_GCMAP_SECTION))
        && !defined.iter().any(|(n, _, _)| n == TEXT_BASE_SYMBOL)
    {
        defined.push((String::from(TEXT_BASE_SYMBOL), 0, false));
    }

    if let Some(base) = text_base {
        for &(name, addr) in residents {
            if defined.iter().any(|(n, _, _)| n == name) {
                return Err(LinkError::DuplicateSymbol(String::from(name)));
            }
            defined.push((
                String::from(name),
                normalized_value(machine, addr).wrapping_sub(base),
                is_thumb_func(machine, addr),
            ));
        }
    }

    let mut regions: Vec<(String, u32)> = Vec::new();
    let mut type_regions: Vec<(String, u32)> = Vec::new();
    let mut eh_referenced = false;
    let mut brackets_referenced = false;
    for obj in objects {
        for s in &obj.symbols {
            if s.defined || s.name.is_empty() {
                continue;
            }
            let of_a_type = s.name.starts_with(TYPE_STATICS_PREFIX);
            if of_a_type || statics_region_suffix(&s.name).is_some() {
                let regions = if of_a_type { &mut type_regions } else { &mut regions };
                match regions.iter_mut().find(|(n, _)| *n == s.name) {
                    Some(r) => r.1 = r.1.max(s.size),
                    None => regions.push((s.name.clone(), s.size)),
                }
            } else if s.name == EH_TAG_SYMBOL {
                eh_referenced = true;
            } else if s.name == STATICS_START_SYMBOL || s.name == STATICS_END_SYMBOL {
                brackets_referenced = true;
            }
        }
    }
    regions.retain(|(n, _)| resolve(&defined, n).is_none());
    type_regions.retain(|(n, _)| resolve(&defined, n).is_none());
    let (ram_base, ram_cap) = ram.unwrap_or(match machine {
        Machine::Arm => (0x2000_1000, 0x1000),
        Machine::RiscV => (0x8030_0000, 0x1000),
    });
    let mut cursor = ram_base;
    let statics_live =
        !regions.is_empty() || !type_regions.is_empty() || eh_referenced || brackets_referenced;
    if statics_live {
        // Only the program's statics record traces the pending exception
        // at word one. An earlier reference can name a library field, so
        // match the region to the record the program defines. A native
        // startup can call the managed entry f0 from a separate object.
        let defining_object = |name: &str| {
            let address = resolve(&defined, name)?;
            objects.iter().zip(&bases).find_map(|(obj, &start)| {
                let end = start + obj.text.len() as u32;
                ((start..end).contains(&address) && defines(obj, name)).then_some(obj)
            })
        };
        let owner = [entry, "f0"].into_iter().find_map(|name| {
            defining_object(name)?.symbols
                .iter()
                .filter(|s| s.defined)
                .find_map(|s| s.name.strip_prefix(STACKMAP_STATICS_PREFIX))
        });
        let suffix = owner.or_else(|| {
            // An entry without a statics record can still reference a region.
            defining_object(entry)?.symbols
                .iter()
                .filter(|s| !s.defined)
                .find_map(|s| statics_region_suffix(&s.name))
        });
        if let Some(suffix) = suffix
            && let Some(pos) = regions
                .iter()
                .position(|(n, _)| statics_region_suffix(n) == Some(suffix))
        {
            let lead = regions.remove(pos);
            regions.insert(0, lead);
        }
        let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
        let laid = regions.iter().chain(&type_regions).map(|(_, size)| u64::from((*size).max(4)).next_multiple_of(4)).sum::<u64>();
        let wanted = laid + 8 + u64::from(bss_total) + u64::from(bss_align);
        if u64::from(ram_base) + wanted > u64::from(u32::MAX) {
            return Err(LinkError::StaticsOverflow {
                needed: u32::try_from(laid + u64::from(bss_total)).unwrap_or(u32::MAX),
                cap: ram_cap,
            });
        }
        if regions.is_empty() {
            // The pending exception needs a tag and a reference before .bss, and before the region
            // of a constructed type, which has no words for it.
            // A link that uses only the statics boundaries keeps a one-word span.
            cursor += if eh_referenced || !type_regions.is_empty() { 8 } else { 4 };
        }
        for (name, size) in regions.iter().chain(&type_regions) {
            defined.push((name.clone(), cursor.wrapping_sub(base), false));
            cursor += (*size).max(4).next_multiple_of(4);
        }
    }

    let mut bss_bases: Vec<u32> = Vec::new();
    bss_bases.resize(objects.len(), 0);
    if bss_total > 0 {
        let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
        cursor = cursor.next_multiple_of(bss_align);
        let run_base = cursor;
        for (oi, off) in bss_run.iter().enumerate() {
            bss_bases[oi] = run_base.wrapping_add(*off).wrapping_sub(base);
        }
        cursor += bss_total;
        for (name, oi, value) in &bss_globals {
            let addr = bss_bases[*oi].wrapping_add(*value);
            match defined.iter().position(|(n, _, _)| n == name) {
                Some(_) => return Err(LinkError::DuplicateSymbol(name.clone())),
                None => defined.push((name.clone(), addr, false)),
            }
        }
    }

    if cursor > ram_base {
        let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
        if statics_live {
            defined.push((String::from(EH_TAG_SYMBOL), ram_base.wrapping_sub(base), false));
            defined.push((
                String::from(STATICS_START_SYMBOL),
                ram_base.wrapping_sub(base),
                false,
            ));
            defined.push((
                String::from(STATICS_END_SYMBOL),
                cursor.wrapping_sub(base),
                false,
            ));
        }
        let needed = cursor - ram_base;
        if needed > ram_cap {
            return Err(LinkError::StaticsOverflow {
                needed,
                cap: ram_cap,
            });
        }
    }

    let mut data_bases: Vec<u32> = alloc::vec![0; objects.len()];
    let mut data_span: Option<(u32, u32)> = None;
    if data_total > 0 {
        let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
        let start = cursor.next_multiple_of(data_align);
        let end = start + data_total;
        for (oi, off) in data_run.iter().enumerate() {
            data_bases[oi] = start.wrapping_add(*off).wrapping_sub(base);
        }
        for (name, oi, value, thumb) in &data_globals {
            let addr = data_bases[*oi].wrapping_add(*value);
            match defined.iter().position(|(n, _, _)| n == name) {
                Some(_) => return Err(LinkError::DuplicateSymbol(name.clone())),
                None => defined.push((name.clone(), addr, *thumb)),
            }
        }
        let needed = end - ram_base;
        if needed > ram_cap {
            return Err(LinkError::StaticsOverflow {
                needed,
                cap: ram_cap,
            });
        }
        data_span = Some((start, end));
    }

    let mut veneers: BTreeMap<u32, u32> = BTreeMap::new();
    if machine == Machine::Arm {
        for (oi, obj) in objects.iter().enumerate() {
            for r in &obj.relocations {
                if r.kind != arm::R_ARM_THM_CALL && r.kind != arm::R_ARM_THM_JUMP24 {
                    continue;
                }
                let sym = &obj.symbols[r.symbol as usize];
                let Some((target, _)) = relocation_target(
                    machine,
                    sym,
                    bases[oi],
                    bss_bases[oi],
                    data_bases[oi],
                    &defined,
                ) else {
                    continue;
                };
                let site = bases[oi] + r.offset;
                let addend = relocation_addend(&text, machine, site, r);
                let delta = i64::from(target) + addend - i64::from(site);
                if !thm_call_in_range(delta) && !veneers.contains_key(&target) {
                    let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
                    let voff = emit_thumb_veneer(&mut text, base.wrapping_add(target) | 1);
                    veneers.insert(target, voff);
                }
            }
        }
    }

    let mut data_load = 0u32;
    if let Some((start, end)) = data_span {
        let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
        align_to(&mut text, 4);
        data_load = text.len() as u32;
        text.resize(text.len() + data_total as usize, 0);
        for (oi, obj) in objects.iter().enumerate() {
            let at = (data_load + data_run[oi]) as usize;
            text[at..at + obj.data.len()].copy_from_slice(&obj.data);
        }
        defined.push((String::from(DATA_LOAD_SYMBOL), data_load, false));
        defined.push((
            String::from(DATA_START_SYMBOL),
            start.wrapping_sub(base),
            false,
        ));
        defined.push((String::from(DATA_END_SYMBOL), end.wrapping_sub(base), false));
    }

    for (oi, obj) in objects.iter().enumerate() {
        for r in &obj.relocations {
            let site = bases[oi] + r.offset;
            apply_relocation(
                &mut text,
                machine,
                site,
                site,
                text_base,
                bases[oi],
                bss_bases[oi],
                data_bases[oi],
                &defined,
                &obj.symbols,
                r,
                &veneers,
            )?;
        }
    }

    if let Some((start, _)) = data_span {
        let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
        for (oi, obj) in objects.iter().enumerate() {
            for r in &obj.data_relocations {
                let at = data_run[oi] + r.offset;
                apply_relocation(
                    &mut text,
                    machine,
                    data_load + at,
                    start.wrapping_add(at).wrapping_sub(base),
                    text_base,
                    bases[oi],
                    bss_bases[oi],
                    data_bases[oi],
                    &defined,
                    &obj.symbols,
                    r,
                    &veneers,
                )?;
            }
        }
    }

    fill_gcmap_blob(&mut text, objects, &defined);

    let debug_sections = link_carried_sections(
        objects,
        &bases,
        &bss_bases,
        &data_bases,
        machine,
        text_base,
        &defined,
    )?;

    let entry_offset =
        resolve(&defined, entry).ok_or_else(|| LinkError::MissingEntry(String::from(entry)))?;
    Ok(LinkedImage {
        text,
        entry_offset,
        symbols: defined.into_iter().map(|(n, a, _)| (n, a)).collect(),
        debug_sections,
    })
}

/// Concatenates every object's carried (non-allocated) sections by NAME and relocates within the
/// result -- the DWARF passthrough. Returns `(name, bytes)` in first-seen order; an empty vec when
/// no input carries debug info, which is the ordinary case and costs one `is_empty` check.
///
/// The whole subtlety here is that TWO address spaces are in play, exactly as DWARF 5 s7.3.1
/// describes. A reference from `.debug_info` to `.debug_abbrev` must resolve to "that contribution
/// to the combined `.debug_abbrev` section" -- a section-relative offset, with no load address in it,
/// because a debug section is never loaded. A reference to a function (`DW_AT_low_pc`, a
/// `DW_OP_addr`) must resolve to a location in the program's VIRTUAL address space -- so it, and
/// only it, takes `text_base`. Getting these two confused yields debug info that looks plausible and
/// points at nothing, so the alloc/non-alloc distinction is carried explicitly below rather than
/// inferred.
fn link_carried_sections(
    objects: &[Object],
    bases: &[u32],
    bss_bases: &[u32],
    data_bases: &[u32],
    machine: Machine,
    text_base: Option<u32>,
    defined: &[Defined],
) -> Result<Vec<(String, Vec<u8>)>, LinkError> {
    if objects.iter().all(|o| o.sections.is_empty()) {
        return Ok(Vec::new());
    }

    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    let mut placed: BTreeMap<(usize, usize), (usize, u32)> = BTreeMap::new();
    for (oi, obj) in objects.iter().enumerate() {
        for (si, sec) in obj.sections.iter().enumerate() {
            if sec.name == STACKMAP_GCMAP_SECTION {
                continue;
            }
            let out_i = match out.iter().position(|(n, _)| *n == sec.name) {
                Some(i) => i,
                None => {
                    out.push((sec.name.clone(), Vec::new()));
                    out.len() - 1
                }
            };
            let data = &mut out[out_i].1;
            align_to(data, sec.addralign);
            placed.insert((oi, si), (out_i, data.len() as u32));
            data.extend_from_slice(&sec.data);
        }
    }

    for (oi, obj) in objects.iter().enumerate() {
        for (si, sec) in obj.sections.iter().enumerate() {
            if sec.name == STACKMAP_GCMAP_SECTION {
                continue;
            }
            let (out_i, contrib) = placed[&(oi, si)];
            for r in &sec.relocations {
                let abs32 = match machine {
                    Machine::Arm => arm::R_ARM_ABS32,
                    Machine::RiscV => riscv::R_RISCV_32,
                };
                if r.kind != abs32 {
                    return Err(LinkError::UnsupportedRelocation(r.kind));
                }
                let sym = &obj.symbols[r.symbol as usize];
                let (target, allocated) = match sym.section {
                    Some(csi) => {
                        let (_, base) = placed[&(oi, csi as usize)];
                        (base + sym.value, false)
                    }
                    None if sym.defined && sym.bss => {
                        (bss_bases[oi].wrapping_add(sym.value), true)
                    }
                    None if sym.defined && sym.data => (
                        data_bases[oi].wrapping_add(symbol_target(machine, sym).0),
                        true,
                    ),
                    None if sym.defined && (sym.name.is_empty() || sym.binding == Binding::Local) => {
                        (bases[oi] + symbol_target(machine, sym).0, true)
                    }
                    None => {
                        let (addr, _) = resolve_sym(defined, &sym.name)
                            .ok_or_else(|| LinkError::UndefinedSymbol(sym.name.clone()))?;
                        (addr, true)
                    }
                };
                let site = contrib + r.offset;
                let data = &mut out[out_i].1;
                let addend = relocation_addend(data, machine, site, r);
                let base = match allocated {
                    true => i64::from(text_base.ok_or(LinkError::AbsoluteNeedsBase)?),
                    false => 0,
                };
                encode_abs32_at(data, site, base + i64::from(target) + addend)?;
            }
        }
    }
    Ok(out)
}

/// Writes a 32-bit little-endian word into a carried section at `site`. Unlike the code path's
/// [`apply_abs32`] this takes the fully-resolved value (the caller has already decided whether a
/// load address belongs in it) and never applies a Thumb bit: a DWARF address names a location, not
/// a branch target, so the interworking bit would corrupt every odd-valued offset it touched.
fn encode_abs32_at(data: &mut [u8], site: u32, value: i64) -> Result<(), LinkError> {
    let slot = data
        .get_mut(site as usize..site as usize + 4)
        .ok_or(LinkError::RelocationOutOfRange(site))?;
    slot.copy_from_slice(&(value as u32).to_le_bytes());
    Ok(())
}

/// On ARM, a Thumb function carries the Thumb bit in its symbol value's low bit (the Lamella backend
/// and `gcc -mthumb` both set it for `STT_FUNC`); that bit is the `T` an `R_ARM_ABS32` reapplies. Data
/// symbols, and any symbol on a non-ARM target, are not Thumb.
///
/// Takes a value the caller has ALREADY established is a function address -- a resident supplied by
/// the host under that name, or a symbol filtered on `SymbolType::Func`. For a symbol of unknown
/// type the question is [`symbol_target`]'s, because parity does not answer it.
fn is_thumb_func(machine: Machine, value: u32) -> bool {
    machine == Machine::Arm && value & 1 == 1
}

/// A symbol's image-relative value and whether an absolute reference to it carries the Thumb bit.
///
/// The Thumb bit lives in the low bit of an `STT_FUNC` symbol's value and ONLY there. For every
/// other symbol type the low bit is part of the ADDRESS: `.rodata.str1.1` holds byte-aligned
/// mergeable strings, so a string constant sits at an odd address as a matter of course, and
/// `.rodata.cst8` is the same shape for constant pools.
///
/// Normalizing that bit away and ORing it back reproduces the address only when the addend is EVEN.
/// With an ODD addend the reference lands one byte low, and nothing announces it -- the value is a
/// plausible address one byte before the intended one, which for a `core::fmt` template is a
/// leading NUL and an empty formatted result.
///
/// So the SYMBOL TYPE is the key and the parity is not: an odd value is Thumb state on a function
/// and a byte offset on everything else.
fn symbol_target(machine: Machine, sym: &lamella_elf::ParsedSymbol) -> (u32, bool) {
    match sym.kind {
        SymbolType::Func => (
            normalized_value(machine, sym.value),
            is_thumb_func(machine, sym.value),
        ),
        SymbolType::NoType | SymbolType::Section => (sym.value, false),
    }
}

/// The assembly-hash suffix of a statics-REGION symbol name, or `None` for any other name. A
/// region suffix is EXACTLY eight lowercase hex digits (the backend's fnv1a32 of the assembly's
/// CIL bytes) -- which is what keeps `__lamella_statics_start`/`__lamella_statics_end` (the
/// zero-span brackets, same prefix) from being mistaken for regions.
fn statics_region_suffix(name: &str) -> Option<&str> {
    let suffix = name.strip_prefix(STATICS_BASE_PREFIX)?;
    (suffix.len() == 8
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(suffix)
}

/// Links `objects` plus, ON DEMAND, only the `archives` members needed to resolve them -- the classic
/// `.a` semantics. Every explicit object is always included; an archive member is pulled only if it
/// defines a symbol still undefined across the current set, iterated to a fixpoint (a pulled member
/// can reference further members). The result is linked exactly as [`link_with_base`] (so it composes
/// with `--gc-sections` -- pull only needed members, then trim unreached functions). `text_base` is
/// `Some` for an absolute-resolving link (see [`link_at_base`]), `None` otherwise.
pub fn link_with_archives(
    objects: &[Object],
    archives: &[Archive],
    entry: &str,
    text_base: Option<u32>,
) -> Result<LinkedImage, LinkError> {
    let included = include_on_demand(objects, archives, &[], None);
    link_with_base(&included, entry, text_base, &[])
}

/// As [`link_with_archives`], but with an EXPLICIT statics RAM window `(base, size in bytes)` for
/// the managed regions + EH word (see the layout pass in `link_with_base_inner`) instead of the
/// per-machine default. This is the per-target RAM-plan input: a board whose statics cannot live
/// at the default window (ARM 0x2000_1000 + 4 KiB, RISC-V 0x8030_0000 + 4 KiB) passes its own.
/// The defined region symbols appear in [`LinkedImage::symbols`] resident-style: their recorded
/// offset plus `text_base` is the absolute RAM address.
pub fn link_with_archives_ram(
    objects: &[Object],
    archives: &[Archive],
    entry: &str,
    text_base: Option<u32>,
    ram: (u32, u32),
) -> Result<LinkedImage, LinkError> {
    let included = include_on_demand(objects, archives, &[], None);
    link_with_base_ram(
        &included,
        entry,
        text_base,
        &[],
        Some(ram),
        DataInit::Refused,
    )
}

/// The explicit objects plus the archive members pulled on demand (see [`link_with_archives`]),
/// with each of `optional_roots` searched for as though something referenced it.
fn include_on_demand(
    objects: &[Object],
    archives: &[Archive],
    optional_roots: &[&str],
    trim_entry: Option<&str>,
) -> Vec<Object> {
    let mut included: Vec<Object> = objects.to_vec();
    let mut pulled: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut service = false;
    loop {
        let undefined = undefined_symbols(&included, optional_roots, service);
        let mut progress = false;
        if !undefined.is_empty() {
            for (ai, archive) in archives.iter().enumerate() {
                for (mi, member) in archive.members.iter().enumerate() {
                    if pulled.contains(&(ai, mi)) || !defines_any(&member.object, &undefined) {
                        continue;
                    }
                    pulled.insert((ai, mi));
                    included.push(member.object.clone());
                    progress = true;
                }
            }
        }
        if progress {
            continue;
        }
        // A pulled member keeps all of its zero-initialized storage.
        // Resolve ordinary imports first so even an allocation reached
        // through an archive can decide whether the service needs RAM.
        if service || !needs_service(&included, trim_entry, optional_roots) {
            break;
        }
        service = true;
    }
    included
}

fn needs_service(objects: &[Object], entry: Option<&str>, optional_roots: &[&str]) -> bool {
    objects.iter().any(|o| defines(o, MANAGED_ENTRY))
        && objects
            .iter()
            .flat_map(|o| &o.symbols)
            .any(|s| finalizer_record(&s.name).is_some())
        && entry.is_none_or(|entry| {
            let selected = descriptor_copies::select(objects);
            let keep = reachable_from(&selected, entry, optional_roots, TableEntries::Called);
            keep.contains(MANAGED_ENTRY) && keep.contains(START_FINALIZERS)
        })
}

/// The global symbols referenced but not defined anywhere in `objects`, each of `optional_roots`
/// counted as referenced.
fn undefined_symbols(
    objects: &[Object],
    optional_roots: &[&str],
    service: bool,
) -> BTreeSet<String> {
    let mut defined: BTreeSet<&str> = BTreeSet::new();
    let mut referenced: BTreeSet<String> =
        optional_roots.iter().map(|root| String::from(*root)).collect();
    for o in objects {
        for s in &o.symbols {
            if s.name.is_empty() || s.binding == Binding::Local {
                continue;
            }
            if s.defined {
                defined.insert(s.name.as_str());
            } else {
                referenced.insert(s.name.clone());
            }
        }
    }
    if service {
        let alternatives: Vec<_> = referenced
            .iter()
            .filter(|name| name.starts_with("lamella_"))
            .map(|name| alloc::format!("{SERVICE_PREFIX}{name}"))
            .collect();
        referenced.extend(alternatives);
        referenced.insert(String::from(START_FINALIZERS));
        referenced.insert(String::from(REGISTER_ALLOCATION));
    }
    referenced
        .into_iter()
        .filter(|n| !defined.contains(n.as_str()))
        .collect()
}

/// Whether `obj` defines any of the `undefined` global symbols (so it should be pulled from its
/// archive).
fn defines_any(obj: &Object, undefined: &BTreeSet<String>) -> bool {
    obj.symbols
        .iter()
        .any(|s| s.defined && s.binding != Binding::Local && undefined.contains(&s.name))
}

/// Selects the relocation set for the target machine. All inputs must agree on the machine,
/// and every managed input must agree on the meaning of the shared exception payload.
fn link_machine(objects: &[Object]) -> Result<Machine, LinkError> {
    let machine = objects.first().ok_or(LinkError::NoObjects)?.machine;
    if objects.iter().any(|o| o.machine != machine) {
        return Err(LinkError::MixedMachines);
    }
    // Both managed emitters mark even a file with no dispatches. Native support files and
    // linker-generated tables have no such record and never interpret the exception payload.
    let mut formats = objects.iter().filter(|o| slots::records_dispatches(o)).map(|o| {
        o.symbols.iter().any(|s| {
            s.defined
                && s.binding == Binding::Local
                && s.size == 0
                && s.name == lamella_elf::EH_OBJECT_RECORD
        })
    });
    if let Some(first) = formats.next()
        && formats.any(|format| format != first)
    {
        return Err(LinkError::MixedExceptionPayloads);
    }
    Ok(machine)
}

/// The image offset a relocation's symbol `sym` resolves to, and whether an absolute reference to it
/// carries the Thumb bit -- or `None` for a name nothing defines. `obj_base`, `bss_base` and
/// `data_base` are where the relocation's own object's text, `.bss` extent and data extent were
/// placed.
///
/// **ONE COPY FOR THE VENEER PASS AND THE RELOCATIONS**, so the target a veneer is planned for is the
/// target the call resolves to.
fn relocation_target(
    machine: Machine,
    sym: &lamella_elf::ParsedSymbol,
    obj_base: u32,
    bss_base: u32,
    data_base: u32,
    defined: &[Defined],
) -> Option<(u32, bool)> {
    if sym.defined && sym.bss {
        return Some((bss_base.wrapping_add(sym.value), false));
    }
    if sym.defined && sym.data {
        let (value, thumb) = symbol_target(machine, sym);
        return Some((data_base.wrapping_add(value), thumb));
    }
    if sym.defined && (sym.name.is_empty() || sym.binding == Binding::Local) {
        let (value, thumb) = symbol_target(machine, sym);
        return Some((obj_base + value, thumb));
    }
    resolve_sym(defined, &sym.name)
}

/// Resolves relocation `r` and patches `text` in place, dispatching on the target `machine` then the
/// relocation type. `site` is where the patched bytes lie in `text`, and `place` is where they run,
/// as an image offset: the two are one for the text, and differ for the data run, whose bytes lie in
/// flash and run from RAM. `defined` maps a name to its image offset; `obj_syms` is the relocation's
/// own object's symbol table (to name `r.symbol`).
#[allow(clippy::too_many_arguments)]
fn apply_relocation(
    text: &mut [u8],
    machine: Machine,
    site: u32,
    place: u32,
    text_base: Option<u32>,
    obj_base: u32,
    bss_base: u32,
    data_base: u32,
    defined: &[Defined],
    obj_syms: &[lamella_elf::ParsedSymbol],
    r: &ParsedRelocation,
    veneers: &BTreeMap<u32, u32>,
) -> Result<(), LinkError> {
    if machine == Machine::RiscV && r.kind == riscv::R_RISCV_RELAX {
        return Ok(());
    }
    let sym = &obj_syms[r.symbol as usize];
    if !keeps_its_target(machine, r.kind) {
        return match relocation_target(machine, sym, obj_base, bss_base, data_base, defined) {
            Some((target, _)) => {
                let addend = relocation_addend(text, machine, site, r);
                apply_abs32(text, site, text_base, i64::from(target) + addend, false)
            }
            None => encode_abs32(text, site, 0, false),
        };
    }
    let (target, target_is_thumb) =
        relocation_target(machine, sym, obj_base, bss_base, data_base, defined)
            .ok_or_else(|| LinkError::UndefinedSymbol(sym.name.clone()))?;
    let target = target as i64;
    let site_i = place as i64;
    let addend = relocation_addend(text, machine, site, r);
    match machine {
        Machine::RiscV => match r.kind {
            riscv::R_RISCV_CALL_PLT => {
                let delta = target + addend - site_i;
                let lo12 = (delta & 0xfff) as u32;
                let hi20 = (((delta + 0x800) >> 12) & 0xfffff) as u32;
                patch_or(text, site as usize, hi20 << 12);
                patch_or(text, site as usize + 4, (lo12 & 0xfff) << 20);
                Ok(())
            }
            riscv::R_RISCV_32 => apply_abs32(text, site, text_base, target + addend, false),
            riscv::R_RISCV_HI20 => {
                let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
                let addr = i64::from(base) + target + addend;
                let hi20 = (((addr + 0x800) >> 12) & 0xfffff) as u32;
                patch_or(text, site as usize, hi20 << 12);
                Ok(())
            }
            riscv::R_RISCV_LO12_I => {
                let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
                let addr = i64::from(base) + target + addend;
                let lo12 = (addr & 0xfff) as u32;
                patch_or(text, site as usize, lo12 << 20);
                Ok(())
            }
            riscv::R_RISCV_LO12_S => {
                let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
                let addr = i64::from(base) + target + addend;
                let lo12 = (addr & 0xfff) as u32;
                patch_or(text, site as usize, ((lo12 >> 5) << 25) | ((lo12 & 0x1f) << 7));
                Ok(())
            }
            riscv::R_LAMELLA_REL_DESC => encode_rel32(text, site, target + addend - site_i),
            other => Err(LinkError::UnsupportedRelocation(other)),
        },
        Machine::Arm => match r.kind {
            arm::R_ARM_THM_CALL => {
                let direct = target + addend - site_i;
                if thm_call_in_range(direct) {
                    encode_thm_call(text, site, direct)
                } else {
                    let voff = veneers
                        .get(&(target as u32))
                        .copied()
                        .ok_or(LinkError::RelocationOutOfRange(site))?;
                    encode_thm_call(text, site, i64::from(voff) + addend - site_i)
                }
            }
            arm::R_ARM_CALL => encode_arm_call(text, site, target + addend - site_i),
            arm::R_ARM_ABS32 => {
                apply_abs32(text, site, text_base, target + addend, target_is_thumb)
            }
            arm::R_LAMELLA_REL_DESC => encode_rel32(text, site, target + addend - site_i),
            arm::R_ARM_THM_JUMP24 => {
                let direct = target + addend - site_i;
                if thm_call_in_range(direct) {
                    encode_thm_call(text, site, direct)
                } else {
                    let voff = veneers
                        .get(&(target as u32))
                        .copied()
                        .ok_or(LinkError::RelocationOutOfRange(site))?;
                    encode_thm_call(text, site, i64::from(voff) + addend - site_i)
                }
            }
            arm::R_ARM_THM_MOVW_ABS_NC => {
                let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
                let full = (i64::from(base) + target + addend) | i64::from(target_is_thumb);
                encode_thm_mov(text, site, (full & 0xFFFF) as u16)
            }
            arm::R_ARM_THM_MOVT_ABS => {
                let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)?;
                let full = (i64::from(base) + target + addend) | i64::from(target_is_thumb);
                encode_thm_mov(text, site, ((full >> 16) & 0xFFFF) as u16)
            }
            other => Err(LinkError::UnsupportedRelocation(other)),
        },
    }
}

/// The relocation's addend `A`. RISC-V, and the ARM objects the Lamella backend emits, use explicit
/// `RELA` addends; a `SHT_REL` ARM object (the `-mthumb` C toolchain's convention) stores the addend
/// implicitly in the instruction field, so the linker extracts it from the call's current encoding.
fn relocation_addend(text: &[u8], machine: Machine, site: u32, r: &ParsedRelocation) -> i64 {
    if r.implicit_addend {
        match (machine, r.kind) {
            (Machine::Arm, arm::R_ARM_THM_CALL) => extract_thm_call(text, site),
            (Machine::Arm, arm::R_ARM_THM_JUMP24) => extract_thm_call(text, site),
            (Machine::Arm, arm::R_ARM_CALL) => extract_arm_call(text, site),
            (Machine::Arm, arm::R_ARM_THM_MOVW_ABS_NC) => extract_thm_mov(text, site),
            (Machine::Arm, arm::R_ARM_THM_MOVT_ABS) => extract_thm_mov(text, site) << 16,
            (Machine::Arm, arm::R_ARM_ABS32) | (Machine::RiscV, riscv::R_RISCV_32) => {
                text.get(site as usize..site as usize + 4).map_or(0, |b| {
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i32 as i64
                })
            }
            _ => 0,
        }
    } else {
        r.addend as i64
    }
}

/// Like [`link`], but with `--gc-sections` dead-stripping first: [`garbage_collect`]'s reachability
/// walk from `entry` decides what survives -- a function's calls AND a data symbol's references, so
/// a reached descriptor keeps the methods its vtable points at and an unreached one takes its
/// vtable's methods with it -- and the survivors are linked exactly as [`link`] links them. This is
/// [`link_at_base_gc`] without a base; the two are one path.
pub fn link_gc(objects: &[Object], entry: &str) -> Result<LinkedImage, LinkError> {
    link_gc_inner(objects, entry, &[], false, None, None, DataInit::Refused)
}

/// Like [`link_gc`], but ALSO folds identical functions (ICF) after dead-stripping: byte-identical
/// reachable functions (the same code + the same relocations by target) merge to one copy, and
/// references to the folded-away ones redirect to the survivor. Conservative -- it does not chase
/// transitively-identical callees -- and SAFE: an ADDRESS-TAKEN function (the target of an
/// `R_ARM_ABS32`/`R_RISCV_32`, and the entry) keeps its own identity and is never folded away, so a
/// function-pointer comparison still behaves. `text_base` is needed iff the program has an absolute
/// relocation (see [`link_at_base`]).
pub fn link_icf(
    objects: &[Object],
    entry: &str,
    text_base: Option<u32>,
) -> Result<LinkedImage, LinkError> {
    link_gc_inner(
        objects,
        entry,
        &[],
        true,
        text_base,
        None,
        DataInit::Refused,
    )
}

/// As [`link_gc`], but pulling archive members on demand first, exactly as [`link_with_archives`]
/// does -- so a program that reaches the runtime-support archive can be measured against its
/// [`link_icf_with_archives`] twin on the SAME input.
///
/// **THE ARCHIVE IS DEAD-STRIPPED HERE AND IS NOT IN THE PRODUCTION LINK, WHICH IS THE WHOLE
/// DIFFERENCE THE SIZE LEDGER MEASURES.** `link_with_archives` pulls a member WHOLE to resolve one
/// undefined symbol and never revisits it, and the AOT driver runs [`garbage_collect`] on the
/// program objects BEFORE the archives are added -- so a seam the program's corlib names but never
/// reaches is charged to every image. Pulling and THEN dead-stripping is what this path does
/// differently, so `text_prod - text_gc` is that charge.
pub fn link_gc_with_archives(
    objects: &[Object],
    archives: &[Archive],
    entry: &str,
    text_base: Option<u32>,
) -> Result<LinkedImage, LinkError> {
    link_gc_inner(
        &include_on_demand(objects, archives, &[], Some(entry)),
        entry,
        &[],
        false,
        text_base,
        None,
        DataInit::Refused,
    )
}

/// As [`link_gc_with_archives`], but placing the statics window the RAM-resident tier needs -- the
/// combination [`link_with_archives_ram`] and [`link_gc_with_archives`] each had half of.
///
/// [`link_with_archives_ram`] pulls an archive member WHOLE to resolve one undefined symbol and
/// never revisits it; [`link_gc_with_archives`] trims but places no window. Use this one wherever a
/// RAM-resident tier would otherwise pay for members it never reaches.
///
/// `optional_roots` are names the link keeps although nothing in it references them, such as a
/// startup hook that code outside the link calls. Each is searched for in the archives as an
/// undefined reference would be, so the member that defines it is pulled, and each roots the
/// dead-strip as `entry` does. A name nothing defines is not an error, and the link then comes out
/// exactly as though it had not been named. This is GNU ld's `--undefined`, whose names are pulled
/// from archives and kept by `--gc-sections` alike.
///
/// **TRIMMING IS WHAT MAKES REACHABILITY ANSWERABLE AT ALL.** While an archive is pulled whole and
/// never trimmed, a symbol's PRESENCE in the image proves only that its MEMBER was pulled -- never
/// that anything reaches it. So no question of the form "is this still reachable" can be asked of an
/// image built the other way. Dead-stripping the archive is what makes reachability answerable at
/// all, which is why this path is the prerequisite for any size investigation rather than a parallel
/// one.
pub fn link_gc_with_archives_ram(
    objects: &[Object],
    archives: &[Archive],
    entry: &str,
    optional_roots: &[&str],
    text_base: Option<u32>,
    ram: (u32, u32),
) -> Result<LinkedImage, LinkError> {
    link_gc_inner(
        &include_on_demand(objects, archives, optional_roots, Some(entry)),
        entry,
        optional_roots,
        false,
        text_base,
        Some(ram),
        DataInit::Refused,
    )
}

/// As [`link_gc_with_archives_ram`], for an image whose startup COPIES INITIALIZED RAM DATA: every
/// object's [`lamella_elf::Object::data`] is laid out as one run in the RAM window, above the
/// statics and the `.bss` run, with its bytes in flash after the text, and the link defines
/// [`DATA_LOAD_SYMBOL`], [`DATA_START_SYMBOL`] and [`DATA_END_SYMBOL`] for the startup to copy it by.
///
/// **THE CALLER PROMISES THE COPY**, before any code reads the data. Every other link refuses an
/// object that carries data ([`LinkError::InitializedDataNotCopied`]), because data placed and never
/// copied runs as whatever RAM held at reset.
///
/// A link in which no object carries data defines none of the three names, and comes out exactly as
/// [`link_gc_with_archives_ram`]'s.
pub fn link_gc_with_archives_ram_and_data(
    objects: &[Object],
    archives: &[Archive],
    entry: &str,
    optional_roots: &[&str],
    text_base: Option<u32>,
    ram: (u32, u32),
) -> Result<LinkedImage, LinkError> {
    link_gc_inner(
        &include_on_demand(objects, archives, optional_roots, Some(entry)),
        entry,
        optional_roots,
        false,
        text_base,
        Some(ram),
        DataInit::Copied,
    )
}

/// As [`link_icf`], but pulling archive members on demand first (see [`link_gc_with_archives`]).
/// The pair exists because the only honest measure of what ICF recovers is the same object set
/// linked both ways: folding measured on a program object alone omits every archive body, and the
/// archive is where a duplicated helper is most likely to appear twice.
pub fn link_icf_with_archives(
    objects: &[Object],
    archives: &[Archive],
    entry: &str,
    text_base: Option<u32>,
) -> Result<LinkedImage, LinkError> {
    link_gc_inner(
        &include_on_demand(objects, archives, &[], Some(entry)),
        entry,
        &[],
        true,
        text_base,
        None,
        DataInit::Refused,
    )
}

/// Dead-strips from `entry` and then links through the ORDINARY layout, optionally folding
/// identical functions on the way (see [`link_gc`] / [`link_icf`]).
///
/// **THE WHOLE POINT OF THIS SHAPE IS THAT IT ANSWERS NO QUESTION TWICE.** Reachability is
/// [`reachable_from`]'s -- the same walk [`garbage_collect`] uses, which follows a data symbol's
/// references as well as a function's calls. Trimming is [`trim_object`]'s. Layout, symbol
/// resolution, the statics window, the stack-map tables and the veneers are
/// [`link_with_base`]'s. What is left here is ICF's own decision and nothing else.
///
/// **ICF IS EXPRESSED AS AN OBJECT REWRITE RATHER THAN A LAYOUT OF ITS OWN**: a folded-away
/// function is dropped from the keep set (which takes its stack-map record with it, by
/// `trim_object`'s existing record rule) and its name is re-defined as an ALIAS of the
/// representative's address. That is the whole difference between `link_gc` and `link_icf`, which
/// is what makes `text_icf` against `text_gc` a measurement of folding rather than of two linkers.
fn link_gc_inner(
    objects: &[Object],
    entry: &str,
    optional_roots: &[&str],
    fold: bool,
    text_base: Option<u32>,
    ram: Option<(u32, u32)>,
    data_init: DataInit,
) -> Result<LinkedImage, LinkError> {
    let machine = link_machine(objects)?;
    let (selected, mut keep) = live_objects(objects, entry, optional_roots, TableEntries::Called);
    let objects = selected.as_ref();
    let folds = match fold {
        true => plan_folds(objects, machine, &keep, entry),
        false => Vec::new(),
    };
    for (away, _) in &folds {
        keep.remove(away);
    }
    let mut trimmed: Vec<Object> = trim_all(objects, &keep, &folds);
    define_fold_aliases(&mut trimmed, &folds);
    link_with_base_ram(&trimmed, entry, text_base, &[], ram, data_init)
}

/// The ICF decision as `(folded-away name, representative name)` pairs, over the functions that
/// SURVIVE dead-stripping. Empty when nothing folds.
///
/// A function is a candidate when it is a defined, sized, non-local `STT_FUNC` symbol that `keep`
/// retains and that exactly ONE object defines. **The extent is `st_value .. st_value + st_size`**,
/// the same extent [`garbage_collect`] and [`trim_object`] take. It is deliberately not the span up
/// to the next function symbol, which would swallow any data laid between two functions.
///
/// **A MULTIPLY-DEFINED NAME IS EXCLUDED, AND NOT AS A REFINEMENT.** `compiler_builtins` emits
/// its `__aeabi_*` soft-float helpers WEAK and several pulled members re-define one, so the same
/// name arrives twice with identical bytes -- an identical fingerprint, which would fold the second
/// copy into the first and hand back the pair `(name, name)`. Dropping `name` from the keep set
/// then deletes BOTH definitions and the alias has nothing to point at: a fold that erases the
/// function it was meant to share. Which copy survives is `link_with_base_inner`'s strong-over-weak
/// rule to decide, not this pass's, so the honest move is not to fold such a name at all.
fn plan_folds(
    objects: &[Object],
    machine: Machine,
    keep: &BTreeSet<String>,
    entry: &str,
) -> Vec<(String, String)> {
    let mut definitions: BTreeMap<&str, usize> = BTreeMap::new();
    for obj in objects {
        for s in &obj.symbols {
            if s.defined && !s.name.is_empty() {
                *definitions.entry(s.name.as_str()).or_default() += 1;
            }
        }
    }
    // Two identical allocation calls can acquire different targets at link
    // time. Keep both bodies when one of them must register the result.
    let mut registering = BTreeSet::new();
    if keep.contains(REGISTER_ALLOCATION) {
        // The native entry and the runtime can both call the managed
        // entry, but only the native entry needs to run setup.
        registering.insert(entry);
        registering.extend(
            objects
                .iter()
                .flat_map(|o| &o.symbols)
                .filter_map(|s| allocation_caller(&s.name)),
        );
    }
    let mut funcs: Vec<Func> = Vec::new();
    for (oi, obj) in objects.iter().enumerate() {
        if resolves_against_its_own_layout(obj) {
            continue;
        }
        let sections = sections_of_symbols(obj);
        let whole = retained_sections(obj, &sections, keep);
        for (si, s) in obj.symbols.iter().enumerate() {
            if !s.defined
                || s.data
                || sections[si].is_some_and(|section| whole.contains(&section))
                || s.size == 0
                || s.name.is_empty()
                || s.binding == Binding::Local
                || s.kind != SymbolType::Func
                || s.name.starts_with(UNREAD_EXCEPTION_PREFIX)
                || !keep.contains(&s.name)
                || definitions.get(s.name.as_str()).copied().unwrap_or(0) != 1
            {
                continue;
            }
            let start = normalized_value(machine, s.value);
            funcs.push((oi, s.name.clone(), start, start + s.size));
        }
    }
    let Some(entry_fi) = funcs.iter().position(|(_, n, _, _)| n == entry) else {
        return Vec::new();
    };
    compute_folds(&funcs, objects, machine, entry_fi, &registering)
        .into_iter()
        .enumerate()
        .filter_map(|(fi, rep)| Some((funcs[fi].1.clone(), funcs[rep?].1.clone())))
        .collect()
}

/// Re-defines each folded-away name as an alias of its representative, in the object that kept the
/// representative.
///
/// The alias carries the representative's `st_value` VERBATIM -- Thumb bit included, since on ARM
/// that bit is what makes an `R_ARM_ABS32` reference re-enter Thumb state -- and its `st_size`,
/// because the alias really does cover those bytes. Nothing is added for a representative that did
/// not survive the trim; [`plan_folds`] elects one from the keep set, so that cannot happen, and a
/// silent skip is still better than a panic in a linker.
fn define_fold_aliases(objects: &mut [Object], folds: &[(String, String)]) {
    for (away, rep) in folds {
        let Some((oi, sym)) = objects.iter().enumerate().find_map(|(oi, o)| {
            o.symbols
                .iter()
                .find(|s| s.defined && s.name == *rep)
                .map(|s| (oi, s.clone()))
        }) else {
            continue;
        };
        objects[oi].symbols.push(lamella_elf::ParsedSymbol {
            name: away.clone(),
            ..sym
        });
    }
}

/// A function for ICF comparison: `(oi, name, start, end)` -- its object + byte range.
type Func = (usize, String, u32, u32);

/// A function's identity for ICF: its code bytes plus its relocations as `(offset-within-function,
/// kind, addend, target)`, sorted. Two functions with equal fingerprints are interchangeable -- the
/// relocation targets must match, so two functions calling different symbols never fold even with
/// identical placeholder bytes; a `SHT_REL` implicit addend rides in the code bytes. A target is its
/// name, except a nameless or local one, which is its place in its own object.
type Fingerprint = (Vec<u8>, Vec<(u32, u32, i32, String)>);

fn function_fingerprint(func: &Func, objects: &[Object]) -> Fingerprint {
    let (oi, _, start, end) = func;
    let code = objects[*oi].text[*start as usize..*end as usize].to_vec();
    let mut relocs: Vec<(u32, u32, i32, String)> = objects[*oi]
        .relocations
        .iter()
        .filter(|r| r.offset >= *start && r.offset < *end)
        .map(|r| {
            let target = objects[*oi]
                .symbols
                .get(r.symbol as usize)
                .map_or(String::new(), |s| {
                    match s.defined && (s.name.is_empty() || s.binding == Binding::Local) {
                        true => alloc::format!("@local:{oi}:{}", r.symbol),
                        false => s.name.clone(),
                    }
                });
            (r.offset - start, r.kind, r.addend, target)
        })
        .collect();
    relocs.sort();
    (code, relocs)
}

/// Decides ICF folding: returns `fold_to`, where `fold_to[fi] = Some(rep)` means function `fi` folds
/// into representative `rep`. `funcs` is the SURVIVING set -- [`plan_folds`] filters it against the
/// dead-strip keep set, so there is no reachability flag to consult here and no way to fold into a
/// representative that is about to be trimmed. Functions are grouped by fingerprint; in each group
/// the non-address-taken duplicates fold into one survivor (an address-taken member preferred as the
/// survivor so its identity is what remains). Address-taken functions and the entry never fold away.
fn compute_folds(
    funcs: &[Func],
    objects: &[Object],
    machine: Machine,
    entry_fi: usize,
    distinct: &BTreeSet<&str>,
) -> Vec<Option<usize>> {
    let mut address_taken: BTreeSet<&str> = BTreeSet::new();
    for obj in objects {
        for r in &obj.relocations {
            let absolute = matches!(
                (machine, r.kind),
                (Machine::Arm, arm::R_ARM_ABS32) | (Machine::RiscV, riscv::R_RISCV_32)
            );
            if absolute {
                if let Some(s) = obj.symbols.get(r.symbol as usize) {
                    address_taken.insert(s.name.as_str());
                }
            }
        }
    }
    let fps: Vec<Fingerprint> = funcs
        .iter()
        .map(|f| function_fingerprint(f, objects))
        .collect();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for fi in 0..funcs.len() {
        if distinct.contains(funcs[fi].1.as_str()) {
            continue;
        }
        match groups.iter_mut().find(|g| fps[g[0]] == fps[fi]) {
            Some(g) => g.push(fi),
            None => groups.push(alloc::vec![fi]),
        }
    }
    let keep_identity = |fi: usize| fi == entry_fi || address_taken.contains(funcs[fi].1.as_str());
    let mut fold_to = alloc::vec![None; funcs.len()];
    for group in &groups {
        if group.len() < 2 {
            continue;
        }
        let rep = group
            .iter()
            .copied()
            .find(|&fi| keep_identity(fi))
            .unwrap_or(group[0]);
        for &fi in group {
            if fi != rep && !keep_identity(fi) {
                fold_to[fi] = Some(rep);
            }
        }
    }
    fold_to
}

/// A defined symbol: its image address (Thumb bit normalized away) and whether it is a Thumb
/// function (the `T` bit an `R_ARM_ABS32` ORs back into an absolute reference, so a `blx` to it
/// re-enters Thumb state).
type Defined = (String, u32, bool);

fn resolve(symbols: &[Defined], name: &str) -> Option<u32> {
    symbols
        .iter()
        .find(|(n, _, _)| n == name)
        .map(|&(_, a, _)| a)
}

/// Like [`resolve`], but also returns whether the symbol is a Thumb function (for `R_ARM_ABS32`'s
/// `T` bit).
fn resolve_sym(symbols: &[Defined], name: &str) -> Option<(u32, bool)> {
    symbols
        .iter()
        .find(|(n, _, _)| n == name)
        .map(|&(_, a, t)| (a, t))
}

/// Pads `text` with zero bytes up to the next multiple of `align` (a power of two; 0/1 = no padding).
fn align_to(text: &mut Vec<u8>, align: u32) {
    let align = align.max(1) as usize;
    while text.len() % align != 0 {
        text.push(0);
    }
}

fn patch_or(text: &mut [u8], off: usize, bits: u32) {
    let w = u32::from_le_bytes([text[off], text[off + 1], text[off + 2], text[off + 3]]) | bits;
    text[off..off + 4].copy_from_slice(&w.to_le_bytes());
}

/// Encodes the signed byte offset `off` into the 32-bit Thumb `BL` (encoding T1) at `site`: the
/// S:J1:J2:imm10:imm11 swizzle, `J{1,2} = NOT(I{1,2} XOR S)` (Armv6-M ARM A6.7.13), fully
/// overwriting the two halfwords (so a `SHT_REL` object's in-place addend bits are cleared). This is
/// the link-time twin of `lamella_asm_arm32`'s `ThumbCall` fixup.
fn encode_thm_call(text: &mut [u8], site: u32, off: i64) -> Result<(), LinkError> {
    if off % 2 != 0 || !(-16_777_216..=16_777_214).contains(&off) {
        return Err(LinkError::RelocationOutOfRange(site));
    }
    let s = ((off >> 24) & 1) as u16;
    let i1 = ((off >> 23) & 1) as u16;
    let i2 = ((off >> 22) & 1) as u16;
    let imm10 = ((off >> 12) & 0x3FF) as u16;
    let imm11 = ((off >> 1) & 0x7FF) as u16;
    let j1 = (i1 ^ s) ^ 1;
    let j2 = (i2 ^ s) ^ 1;
    let site = site as usize;
    let slot = text
        .get_mut(site..site + 4)
        .ok_or(LinkError::RelocationOutOfRange(site as u32))?;
    let hw2_old = u16::from_le_bytes([slot[2], slot[3]]);
    let hw1 = 0xF000 | (s << 10) | imm10;
    let hw2 = 0x9000 | (hw2_old & 0x4000) | (j1 << 13) | (j2 << 11) | imm11;
    slot[0..2].copy_from_slice(&hw1.to_le_bytes());
    slot[2..4].copy_from_slice(&hw2.to_le_bytes());
    Ok(())
}

/// Writes the 16-bit immediate `imm16` into a Thumb-2 `MOVW`/`MOVT` at `site`, splitting it across the
/// four scattered fields (imm4 = hw1[3:0], i = hw1[10], imm3 = hw2[14:12], imm8 = hw2[7:0]) and preserving
/// everything else -- the opcode and `Rd` (hw2[11:8]). The MOVW/MOVT distinction (hw1[7]) and which half
/// of the address is passed are the caller's; this is the shared field-packing.
fn encode_thm_mov(text: &mut [u8], site: u32, imm16: u16) -> Result<(), LinkError> {
    let site = site as usize;
    let slot = text
        .get_mut(site..site + 4)
        .ok_or(LinkError::RelocationOutOfRange(site as u32))?;
    let hw1 = u16::from_le_bytes([slot[0], slot[1]]);
    let hw2 = u16::from_le_bytes([slot[2], slot[3]]);
    let imm4 = (imm16 >> 12) & 0xF;
    let i = (imm16 >> 11) & 1;
    let imm3 = (imm16 >> 8) & 0x7;
    let imm8 = imm16 & 0xFF;
    let hw1 = (hw1 & !((1 << 10) | 0xF)) | (i << 10) | imm4;
    let hw2 = (hw2 & !((0x7 << 12) | 0xFF)) | (imm3 << 12) | imm8;
    slot[0..2].copy_from_slice(&hw1.to_le_bytes());
    slot[2..4].copy_from_slice(&hw2.to_le_bytes());
    Ok(())
}

/// The 16-bit immediate currently encoded in a Thumb-2 `MOVW`/`MOVT` at `site` -- the implicit addend of a
/// `SHT_REL` `R_ARM_THM_MOVW_ABS_NC`/`MOVT_ABS` (the inverse of [`encode_thm_mov`]; a fresh
/// `movw rd, #:lower16:sym` reads back 0). The caller shifts a MOVT's result into the high half.
fn extract_thm_mov(text: &[u8], site: u32) -> i64 {
    let site = site as usize;
    let Some(b) = text.get(site..site + 4) else {
        return 0;
    };
    let hw1 = u16::from_le_bytes([b[0], b[1]]);
    let hw2 = u16::from_le_bytes([b[2], b[3]]);
    let imm4 = hw1 & 0xF;
    let i = (hw1 >> 10) & 1;
    let imm3 = (hw2 >> 12) & 0x7;
    let imm8 = hw2 & 0xFF;
    i64::from((imm4 << 12) | (i << 11) | (imm3 << 8) | imm8)
}

/// Whether a Thumb `BL` can reach `off` -- a halfword-even displacement within +/-16 MB.
fn thm_call_in_range(off: i64) -> bool {
    off % 2 == 0 && (-16_777_216..=16_777_214).contains(&off)
}

/// Appends an ARMv6-M long-branch VENEER to `text` (4-byte aligned) and returns its offset. A `BL` that
/// cannot reach a far target instead reaches this trampoline, which loads the absolute `target` (Thumb
/// bit set) and `bx`es to it. It preserves r0-r3 (the call's arguments -- only r0 is touched, saved and
/// restored) and LR (so the callee returns straight to the original caller, never back here). `mov ip,
/// r0` is used because `ldr ip, [pc]` (a high register) does not encode on ARMv6-M.
fn emit_thumb_veneer(text: &mut Vec<u8>, target: u32) -> u32 {
    align_to(text, 4);
    let offset = text.len() as u32;
    text.extend_from_slice(&[0x01, 0xB4]);
    text.extend_from_slice(&[0x02, 0x48]);
    text.extend_from_slice(&[0x84, 0x46]);
    text.extend_from_slice(&[0x01, 0xBC]);
    text.extend_from_slice(&[0x60, 0x47]);
    text.extend_from_slice(&[0x00, 0xBF]);
    text.extend_from_slice(&target.to_le_bytes());
    offset
}

/// The signed byte offset currently encoded in the Thumb `BL` at `site` -- the implicit addend of a
/// `SHT_REL` `R_ARM_THM_CALL` (the inverse of [`encode_thm_call`]; a freshly assembled `bl symbol`
/// reads back -4, the Thumb pipeline bias).
fn extract_thm_call(text: &[u8], site: u32) -> i64 {
    let site = site as usize;
    let Some(b) = text.get(site..site + 4) else {
        return 0;
    };
    let hw1 = u16::from_le_bytes([b[0], b[1]]) as i64;
    let hw2 = u16::from_le_bytes([b[2], b[3]]) as i64;
    let s = (hw1 >> 10) & 1;
    let imm10 = hw1 & 0x3FF;
    let j1 = (hw2 >> 13) & 1;
    let j2 = (hw2 >> 11) & 1;
    let imm11 = hw2 & 0x7FF;
    let i1 = (j1 ^ s) ^ 1;
    let i2 = (j2 ^ s) ^ 1;
    let off = (s << 24) | (i1 << 23) | (i2 << 22) | (imm10 << 12) | (imm11 << 1);
    off - (s << 25)
}

/// Encodes the signed byte offset `off` into the A32 `BL` (encoding A1) at `site`: the 24-bit
/// word-scaled immediate in bits[23:0], preserving the condition + opcode in bits[31:24].
fn encode_arm_call(text: &mut [u8], site: u32, off: i64) -> Result<(), LinkError> {
    if off % 4 != 0 || !(-33_554_432..=33_554_428).contains(&off) {
        return Err(LinkError::RelocationOutOfRange(site));
    }
    let imm24 = ((off >> 2) & 0xFF_FFFF) as u32;
    let site = site as usize;
    let slot = text
        .get_mut(site..site + 4)
        .ok_or(LinkError::RelocationOutOfRange(site as u32))?;
    let instr = u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]);
    let new = (instr & 0xFF00_0000) | imm24;
    slot.copy_from_slice(&new.to_le_bytes());
    Ok(())
}

/// The signed byte offset currently encoded in the A32 `BL` at `site` -- the implicit addend of a
/// `SHT_REL` `R_ARM_CALL` (a freshly assembled A32 `bl symbol` reads back -8, the ARM pipeline bias).
fn extract_arm_call(text: &[u8], site: u32) -> i64 {
    let site = site as usize;
    let Some(b) = text.get(site..site + 4) else {
        return 0;
    };
    let imm24 = (u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & 0xFF_FFFF) as i64;
    let off = imm24 << 2;
    if off & (1 << 25) != 0 {
        off - (1 << 26)
    } else {
        off
    }
}

/// Resolves an absolute 32-bit reference: needs the load base (`value` = `S + A` is an image offset),
/// so it errors when the link is base-agnostic; otherwise writes `text_base + value` (`| T`).
fn apply_abs32(
    text: &mut [u8],
    site: u32,
    text_base: Option<u32>,
    value: i64,
    thumb: bool,
) -> Result<(), LinkError> {
    let base = text_base.ok_or(LinkError::AbsoluteNeedsBase)? as i64;
    encode_abs32(text, site, base + value, thumb)
}

/// Writes the signed 32-bit relative `value` (already `S + A - P`) at `site` as a plain little-endian
/// word -- no Thumb-bit forcing and no `text_base` (the value is position-independent). The
/// `R_LAMELLA_REL_DESC` vtable-slot twin of [`encode_abs32`].
fn encode_rel32(text: &mut [u8], site: u32, value: i64) -> Result<(), LinkError> {
    let word = value as u32;
    let site = site as usize;
    let slot = text
        .get_mut(site..site + 4)
        .ok_or(LinkError::RelocationOutOfRange(site as u32))?;
    slot.copy_from_slice(&word.to_le_bytes());
    Ok(())
}

/// Writes the absolute 32-bit `value` (already `text_base + S + A`) at `site`, ORing in `thumb` as
/// the low bit (the ARM ELF `(S + A) | T`, RISC-V passes `false`). Overwrites the word (so a
/// `SHT_REL` object's in-place addend is cleared after `relocation_addend` read it).
fn encode_abs32(text: &mut [u8], site: u32, value: i64, thumb: bool) -> Result<(), LinkError> {
    let word = value as u32 | thumb as u32;
    let site = site as usize;
    let slot = text
        .get_mut(site..site + 4)
        .ok_or(LinkError::RelocationOutOfRange(site as u32))?;
    slot.copy_from_slice(&word.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    mod descriptors;

    use super::*;
    use alloc::vec;
    use lamella_elf::{
        ArchiveMember, Binding, Machine, Relocation, Section, Symbol, SymbolSection, SymbolType,
        arm, read_object, riscv, write_relocatable_object, write_relocatable_object_with_sections,
    };

    /// Every name family the backend emits, classified. Written from the shapes actually observed
    /// in emitted objects rather than from the classifier, so a family it cannot see is a failing
    /// row here rather than a silent `Unknown` in a message.
    #[test]
    fn an_unresolved_name_is_classified_by_the_shape_the_backend_emitted_it_under() {
        for name in [
            "lamella_gc_alloc",
            "lamella_char_to_string",
            "lamella_fabs",
            "lamella_thread_yield",
        ] {
            assert_eq!(
                undefined_provider(name),
                UndefinedProvider::RuntimeSupport,
                "{name} is a runtime-support seam"
            );
        }
        for name in [
            "Lamella.Hardware.Mmio.Write32.II.v",
            "System.Object.Equals.o.z",
            "System.Object.GetHashCode..i",
            "Lamella.Hardware.Mmio..ctor..v",
        ] {
            assert_eq!(
                undefined_provider(name),
                UndefinedProvider::ManagedAssembly,
                "{name} is a managed method reached across an assembly boundary"
            );
        }
        for name in ["__lamella_statics_7f58c4c2", "__lamella_typedesc_6ecd7930_33554521"] {
            assert_eq!(
                undefined_provider(name),
                UndefinedProvider::LinkerDefined,
                "{name} is defined by a later linker pass"
            );
        }
        for name in ["L22f7906e.f2", "L22f7906e.f5"] {
            assert_eq!(
                undefined_provider(name),
                UndefinedProvider::Unknown,
                "{name} is an internal library symbol, not a managed method"
            );
        }
        assert_eq!(undefined_provider("f0"), UndefinedProvider::Unknown);
    }

    /// The rendering, at the two families a user's composition mistake actually produces. Asserted
    /// on content rather than on the whole string so wording can move without a test pinning it.
    #[test]
    fn an_undefined_symbol_renders_the_input_that_would_have_defined_it() {
        let seam = LinkError::UndefinedSymbol(String::from("lamella_gc_alloc"));
        let rendered = alloc::format!("{seam}");
        assert!(rendered.contains("lamella_gc_alloc"), "{rendered}");
        assert!(rendered.contains("runtime-support archive"), "{rendered}");
        assert!(rendered.contains("allocation"), "{rendered}");

        let managed = LinkError::UndefinedSymbol(String::from("Lamella.Hardware.Mmio.Write32.II.v"));
        let rendered = alloc::format!("{managed}");
        assert!(rendered.contains("library object"), "{rendered}");
        assert!(rendered.contains("COMPILE"), "{rendered}");

        assert_ne!(
            alloc::format!("{seam}"),
            alloc::format!("{managed}"),
            "each family names its own missing input"
        );
    }

    /// The rendering is a RENDERING, not a string that happens to contain the symbol.
    ///
    /// The derived `Debug` contains the symbol too and nothing else, so a `Display` that fell back to
    /// it would satisfy every content assertion above while handing a reader the unactionable form
    /// the `Display` exists to replace. Asserting the content without asserting the difference would
    /// leave that substitution invisible.
    #[test]
    fn the_rendered_failure_is_not_merely_the_debug_form() {
        let seam = LinkError::UndefinedSymbol(String::from("lamella_gc_alloc"));
        let rendered = alloc::format!("{seam}");
        let debug = alloc::format!("{seam:?}");
        assert_ne!(rendered, debug, "Display must not fall back to Debug");
        assert!(
            !debug.contains("runtime-support archive"),
            "the Debug form is the unactionable one this exists to replace: {debug}"
        );
    }

    /// What a carried-section relocation points at: a function in the loaded image, or another
    /// carried section (named by the nameless `STT_SECTION` symbol a real toolchain emits).
    enum DTarget {
        Code(&'static str),
        Section(&'static str),
    }

    /// Builds an object with carried DWARF sections by EMITTING one and reading it back -- so every
    /// test below exercises the writer, the reader, and the linker together, in the shape a real
    /// toolchain object takes. (It was hand-built before the writer could emit carried sections.)
    ///
    /// Cross-section references are made through NAMELESS `STT_SECTION` symbols, exactly as LLVM
    /// emits them, which is the case a name-keyed linker structurally cannot resolve.
    fn debug_obj(
        machine: Machine,
        text: &[u8],
        funcs: &[(&str, u32, u32)],
        debug: &[(&str, &[u8], &[(u32, DTarget)])],
    ) -> Object {
        let abs32 = match machine {
            Machine::Arm => arm::R_ARM_ABS32,
            Machine::RiscV => riscv::R_RISCV_32,
        };
        let mut symbols: Vec<Symbol> = funcs
            .iter()
            .map(|&(name, value, size)| Symbol {
                name,
                value,
                size,
                binding: Binding::Global,
                kind: SymbolType::Func,
                section: SymbolSection::Text,
            })
            .collect();
        let section_syms = symbols.len() as u32;
        for i in 0..debug.len() {
            symbols.push(Symbol {
                name: "",
                value: 0,
                size: 0,
                binding: Binding::Local,
                kind: SymbolType::Section,
                section: SymbolSection::InSection(i as u32),
            });
        }
        let relocs: Vec<Vec<Relocation>> = debug
            .iter()
            .map(|&(_, _, rs)| {
                rs.iter()
                    .map(|(offset, target)| Relocation {
                        offset: *offset,
                        symbol: match target {
                            DTarget::Code(n) => {
                                funcs.iter().position(|&(f, _, _)| f == *n).unwrap() as u32
                            }
                            DTarget::Section(n) => {
                                section_syms
                                    + debug.iter().position(|&(dn, _, _)| dn == *n).unwrap() as u32
                            }
                        },
                        kind: abs32,
                        addend: 0,
                    })
                    .collect()
            })
            .collect();
        let sections: Vec<Section> = debug
            .iter()
            .enumerate()
            .map(|(i, &(name, data, _))| Section {
                name,
                flags: 0,
                addralign: 1,
                data,
                relocations: &relocs[i],
            })
            .collect();
        read_object(&write_relocatable_object_with_sections(
            machine, text, &symbols, &[], &sections,
        ))
        .expect("an emitted object with carried sections reads back")
    }

    /// Reads the 32-bit little-endian word a carried section holds at `offset`.
    fn debug_word(image: &LinkedImage, name: &str, offset: usize) -> u32 {
        let (_, data) = image
            .debug_sections
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("no {name} in the linked image"));
        u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ])
    }

    fn obj(text: &[u8], syms: &[Symbol], relocs: &[Relocation]) -> Object {
        read_object(&write_relocatable_object(
            Machine::RiscV,
            text,
            syms,
            relocs,
        ))
        .unwrap()
    }

    fn obj_arm(text: &[u8], syms: &[Symbol], relocs: &[Relocation]) -> Object {
        read_object(&write_relocatable_object(Machine::Arm, text, syms, relocs)).unwrap()
    }

    fn func(name: &'static str, value: u32, size: u32) -> Symbol<'static> {
        Symbol {
            name,
            value,
            size,
            binding: Binding::Global,
            kind: SymbolType::Func,
            section: SymbolSection::Text,
        }
    }

    fn undef(name: &'static str) -> Symbol<'static> {
        Symbol {
            name,
            value: 0,
            size: 0,
            binding: Binding::Global,
            kind: SymbolType::NoType,
            section: SymbolSection::Undefined,
        }
    }

    /// An undefined reference CARRYING a size -- the statics-region shape (`st_size` = the
    /// region's byte size, the linker's RAM-layout input).
    fn undef_sized(name: &'static str, size: u32) -> Symbol<'static> {
        Symbol {
            name,
            value: 0,
            size,
            binding: Binding::Global,
            kind: SymbolType::NoType,
            section: SymbolSection::Undefined,
        }
    }

    fn weak(name: &'static str, value: u32, size: u32) -> Symbol<'static> {
        Symbol {
            name,
            value,
            size,
            binding: Binding::Weak,
            kind: SymbolType::Func,
            section: SymbolSection::Text,
        }
    }

    fn data(name: &'static str, value: u32, size: u32) -> Symbol<'static> {
        Symbol {
            name,
            value,
            size,
            binding: Binding::Global,
            kind: SymbolType::NoType,
            section: SymbolSection::Text,
        }
    }

    /// A weak DATA symbol (a stack-map record's shape).
    fn weak_data(name: &'static str, value: u32, size: u32) -> Symbol<'static> {
        Symbol {
            name,
            value,
            size,
            binding: Binding::Weak,
            kind: SymbolType::NoType,
            section: SymbolSection::Text,
        }
    }

    /// An object carrying a `.lamella_gcmap` section beside its `.text`, which is how the ARM
    /// backend hands the linker its per-function safepoint fragments.
    fn obj_arm_gcmap(
        text: &[u8],
        syms: &[Symbol],
        relocs: &[Relocation],
        gcmap: &[u8],
    ) -> Object {
        read_object(&lamella_elf::write_relocatable_object_with_sections(
            Machine::Arm,
            text,
            syms,
            relocs,
            &[lamella_elf::Section {
                name: STACKMAP_GCMAP_SECTION,
                flags: 0,
                addralign: 4,
                data: gcmap,
                relocations: &[],
            }],
        ))
        .unwrap()
    }

    /// One `.lamella_gcmap` fragment for `name`: each `(rel_pc, nrefs)` becomes an entry whose tail
    /// is `[frame_size=8][saved_bytes=8][nrefs][ref_offsets..][ntagged=0]`. An ODD `nrefs` makes the
    /// tail 10 bytes rather than 8, which is what exercises the fragment's 4-byte entry padding.
    fn gcmap_fragment(name: &str, entries: &[(u32, u16)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for &(rel_pc, nrefs) in entries {
            let mut tail = Vec::new();
            tail.extend_from_slice(&8u16.to_le_bytes());
            tail.extend_from_slice(&8u16.to_le_bytes());
            tail.extend_from_slice(&nrefs.to_le_bytes());
            for r in 0..nrefs {
                tail.extend_from_slice(&(r * 4).to_le_bytes());
            }
            tail.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&rel_pc.to_le_bytes());
            out.extend_from_slice(&(tail.len() as u32).to_le_bytes());
            out.extend_from_slice(&tail);
            while out.len() % 4 != 0 {
                out.push(0);
            }
        }
        out
    }

    /// The synthesized map as `(key, tail)` rows, read back out of a linked image.
    fn decode_gcmap(img: &LinkedImage) -> Vec<(u32, Vec<u8>)> {
        let (_, at) = img
            .symbols
            .iter()
            .find(|(n, _)| n == STACKMAP_BLOB_SYMBOL)
            .expect("the linker defines the stack-map blob")
            .clone();
        let blob = &img.text[at as usize..];
        let count = u32::from_le_bytes(blob[0..4].try_into().unwrap()) as usize;
        let mut rows = Vec::new();
        let mut off = 4;
        for _ in 0..count {
            let key = u32::from_le_bytes(blob[off..off + 4].try_into().unwrap());
            let nrefs = u16::from_le_bytes(blob[off + 8..off + 10].try_into().unwrap()) as usize;
            let ntag_at = off + 10 + nrefs * 2;
            let ntagged = u16::from_le_bytes(blob[ntag_at..ntag_at + 2].try_into().unwrap()) as usize;
            let end = ntag_at + 2 + ntagged * 2;
            rows.push((key, blob[off + 4..end].to_vec()));
            off = end;
        }
        rows
    }

    /// THE INVARIANT THE RETURN-ADDRESS MAP NEVER HAD A GUARD FOR, AND THE ONE THAT MATTERS:
    /// every key must be an offset INSIDE some surviving function, because a key is what a collector
    /// matches a return address against. A map whose keys are anything else -- label ids, pre-layout
    /// offsets, offsets into a text that dead-stripping has since repacked -- looks perfectly
    /// well-formed and finds no frame.
    #[test]
    fn every_stack_map_key_lands_inside_a_surviving_function() {
        let text = alloc::vec![0u8; 16];
        let prog = obj_arm_gcmap(
            &text,
            &[func("f0", 1, 8), func("f1", 9, 8)],
            &[],
            &[
                gcmap_fragment("f0", &[(4, 1)]),
                gcmap_fragment("f1", &[(0, 0), (4, 2)]),
            ]
            .concat(),
        );
        let img = link_at_base(&[prog], "f0", 0x1000).unwrap();
        let extents: Vec<(u32, u32)> = alloc::vec![(0, 8), (8, 16)];
        let rows = decode_gcmap(&img);
        assert_eq!(rows.len(), 3, "three safepoints across two functions");
        for (key, _) in &rows {
            assert!(
                extents.iter().any(|&(lo, hi)| *key >= lo && *key < hi),
                "key {key} is not inside any function extent {extents:?}"
            );
        }
        assert!(
            rows.windows(2).all(|w| w[0].0 <= w[1].0),
            "the map is sorted for the collector's binary search"
        );
        assert_eq!(
            rows.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            alloc::vec![4, 8, 12],
            "f0+4, f1+0, f1+4 against f1 laid at 8"
        );
    }

    /// The recovery this move exists for: a function that does NOT survive dead-stripping pays
    /// nothing for the safepoints the compiler saw in it. Under the old emission the map was built
    /// from every DECLARED method before the linker had dropped anything.
    #[test]
    fn a_dead_functions_safepoints_are_not_in_the_map() {
        let text = alloc::vec![0u8; 16];
        let live = obj_arm_gcmap(
            &text,
            &[func("f0", 1, 8), func("dead0", 9, 8)],
            &[],
            &[
                gcmap_fragment("f0", &[(4, 1)]),
                gcmap_fragment("dead0", &[(0, 3), (4, 1)]),
            ]
            .concat(),
        );
        let with_dead = decode_gcmap(&link_at_base(&[live.clone()], "f0", 0x1000).unwrap());
        assert_eq!(with_dead.len(), 3, "nothing stripped yet: all three entries");

        let trimmed = garbage_collect(&[live], "f0");
        assert!(
            !trimmed[0].symbols.iter().any(|s| s.name == "dead0"),
            "dead0 is unreachable from f0 and should be stripped"
        );
        let rows = decode_gcmap(&link_at_base(&trimmed, "f0", 0x1000).unwrap());
        assert_eq!(
            rows.len(),
            1,
            "only the surviving function's safepoint is in the map"
        );
        assert_eq!(rows[0].0, 4, "and it is keyed at f0+4");
    }

    /// The fragments are an INPUT: they are not `SHF_ALLOC`, they are not carried out as a debug
    /// section, and the only thing the image gets from them is the synthesized map.
    #[test]
    fn gcmap_fragments_do_not_reach_the_image() {
        let text = alloc::vec![0u8; 8];
        let prog = obj_arm_gcmap(
            &text,
            &[func("f0", 1, 8)],
            &[],
            &gcmap_fragment("f0", &[(4, 1)]),
        );
        let img = link_at_base(&[prog], "f0", 0x1000).unwrap();
        assert!(
            !img.debug_sections
                .iter()
                .any(|(n, _)| n == STACKMAP_GCMAP_SECTION),
            "fragments are consumed by synthesis, not carried through"
        );
        assert_eq!(img.text.len(), 8 + 4 + 14);
        assert!(
            img.symbols.iter().any(|(n, _)| n == TEXT_BASE_SYMBOL),
            "the linker defines the base a collector subtracts"
        );
        assert_eq!(
            img.symbols
                .iter()
                .find(|(n, _)| n == TEXT_BASE_SYMBOL)
                .unwrap()
                .1,
            0,
            "and it is the image's .text start"
        );
    }

    /// A minimal 16-byte METHOD_SLOTS stack-map record: `[func_addr=0][code_size][mode=1]`
    /// `[frame_words][ret_lr_word][root_count=0]` -- enough for the linker-side rules, which never
    /// parse a record's body (they act on the symbol name and its relocation).
    fn smrec_bytes(code_size: u32, frame_words: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&code_size.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&frame_words.to_le_bytes());
        out.extend_from_slice(&(frame_words - 1).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn check_exception_region(machine: Machine, wrapper: bool) {
        let (thumb, kind) = match machine {
            Machine::Arm => (1, arm::R_ARM_ABS32),
            Machine::RiscV => (0, riscv::R_RISCV_32),
        };
        let object = |text: &[u8], symbols: &[Symbol], relocs: &[Relocation]| {
            read_object(&write_relocatable_object(machine, text, symbols, relocs)).unwrap()
        };
        let abs = |offset, symbol| Relocation { offset, symbol, kind, addend: 0 };
        let own = "__lamella_statics_aaaaaaaa";
        let other = "__lamella_statics_bbbbbbbb";
        let record = "__lamella_smstat_aaaaaaaa";
        // The program reads a library field before its own statics. Only its
        // own stack map lists word one as a managed pointer.
        let mut text = [0u8; 32];
        text[16..20].copy_from_slice(&16u32.to_le_bytes());
        text[20..22].copy_from_slice(&2u16.to_le_bytes());
        text[26..28].copy_from_slice(&1u16.to_le_bytes());
        text[28..30].copy_from_slice(&0x4001u16.to_le_bytes());
        let program = object(
            &text,
            &[
                func("f0", thumb, 12),
                undef_sized(other, 12),
                undef("raise"),
                undef(EH_TAG_SYMBOL),
                weak_data(record, 12, 20),
                undef_sized(own, 16),
            ],
            &[abs(0, 1), abs(4, 2), abs(8, 3), abs(12, 5)],
        );
        let mut lib_text = [0u8; 20];
        lib_text[8..12].copy_from_slice(&12u32.to_le_bytes());
        lib_text[12..14].copy_from_slice(&2u16.to_le_bytes());
        let library = object(
            &lib_text,
            &[
                func("raise", thumb, 4),
                undef_sized(other, 12),
                weak_data("__lamella_smstat_bbbbbbbb", 4, 16),
            ],
            &[abs(0, 1), abs(4, 1)],
        );
        let mut objects = vec![program];
        let entry = if wrapper {
            objects.push(object(&[0; 4], &[func("_start", thumb, 4), undef("f0")], &[abs(0, 1)]));
            "_start"
        } else {
            "f0"
        };
        let archives = [Archive {
            members: vec![ArchiveMember { name: String::from("raise.o"), object: library.clone() }],
        }];
        let base = 0x100;
        let from_archive = link_gc_with_archives(&objects, &archives, entry, Some(base)).unwrap();
        objects.insert(0, library);
        for image in [
            from_archive,
            link_at_base(&objects, entry, base).unwrap(),
            link_at_base_gc(&objects, entry, base).unwrap(),
        ] {
            let tag = base + symbol_in(&image, EH_TAG_SYMBOL);
            let roots = word_in(&image.text, symbol_in(&image, record));
            assert_eq!(roots + 4, tag + 4, "the collector must visit the pending exception");
            assert_eq!(roots, base + symbol_in(&image, own));
            assert_eq!(roots + 16, base + symbol_in(&image, other));
        }
    }

    #[test]
    fn arm_exception_pair_precedes_bss_without_a_managed_region() {
        check_exception_pair_before_bss(Machine::Arm);
    }

    #[test]
    fn riscv_exception_pair_precedes_bss_without_a_managed_region() {
        check_exception_pair_before_bss(Machine::RiscV);
    }

    fn check_exception_pair_before_bss(machine: Machine) {
        let (thumb, kind) = match machine {
            Machine::Arm => (1, arm::R_ARM_ABS32),
            Machine::RiscV => (0, riscv::R_RISCV_32),
        };
        let mut program = read_object(&write_relocatable_object(
            machine,
            &[0; 8],
            &[func("f0", thumb, 8), undef(EH_TAG_SYMBOL), data("state", 0, 4)],
            &[
                Relocation { offset: 0, symbol: 1, kind, addend: 0 },
                Relocation { offset: 4, symbol: 2, kind, addend: 0 },
            ],
        )).unwrap();
        // The object writer emits only text here. Put state in .bss as the reader does.
        let state = program.symbols.iter().position(|s| s.name == "state").unwrap();
        program.symbols[state].bss = true;
        program.input_sections[0].symbols.retain(|&i| i as usize != state);
        program.bss_len = 4;
        program.bss_align = 4;

        let objects = [program];
        let base = 0x100;
        for image in [
            link_at_base(&objects, "f0", base).unwrap(),
            link_at_base_gc(&objects, "f0", base).unwrap(),
        ] {
            let tag = base + symbol_in(&image, EH_TAG_SYMBOL);
            let state = base + symbol_in(&image, "state");
            assert_eq!(state, tag + 8, "the payload at tag + 4 needs its own word");
            assert_eq!(word_in(&image.text, 0), tag);
            assert_eq!(word_in(&image.text, 4), state);
            assert_eq!(base + symbol_in(&image, STATICS_END_SYMBOL), state + 4);
        }
        assert!(matches!(
            link_gc_with_archives_ram(&objects, &[], "f0", &[], Some(base), (0x2000_1000, 8)),
            Err(LinkError::StaticsOverflow { needed: 12, cap: 8 })
        ));
    }

    #[test]
    fn the_programs_exception_region_precedes_a_referenced_library() {
        for machine in [Machine::Arm, Machine::RiscV] {
            check_exception_region(machine, false);
        }
    }

    #[test]
    fn a_native_startup_still_uses_the_programs_exception_region() {
        for machine in [Machine::Arm, Machine::RiscV] {
            check_exception_region(machine, true);
        }
    }

    #[test]
    fn statics_regions_lay_out_entry_first_with_eh_alias_and_brackets() {
        let lib = obj_arm(
            &[0x70, 0x47, 0x00, 0x00, 0, 0, 0, 0],
            &[
                func("g", 1, 4),
                undef_sized("__lamella_statics_bbbbbbbb", 8),
            ],
            &[Relocation {
                offset: 4,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 4,
            }],
        );
        let prog = obj_arm(
            &[0x70, 0x47, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0],
            &[
                func("f0", 1, 4),
                undef_sized("__lamella_statics_aaaaaaaa", 12),
                undef("__lamella_eh_tag"),
            ],
            &[
                Relocation {
                    offset: 4,
                    symbol: 1,
                    kind: arm::R_ARM_ABS32,
                    addend: 8,
                },
                Relocation {
                    offset: 8,
                    symbol: 2,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                },
            ],
        );
        let base = 0x100u32;
        let img = link_at_base(&[lib, prog], "f0", base).unwrap();
        let addr = |name: &str| {
            img.symbols
                .iter()
                .find(|(n, _)| n == name)
                .map(|&(_, off)| off.wrapping_add(base))
                .unwrap_or_else(|| panic!("{name} is defined"))
        };
        assert_eq!(addr("__lamella_statics_aaaaaaaa"), 0x2000_1000, "entry first");
        assert_eq!(addr("__lamella_statics_bbbbbbbb"), 0x2000_100C);
        assert_eq!(addr(EH_TAG_SYMBOL), 0x2000_1000, "EH = entry region word 0");
        assert_eq!(addr(STATICS_START_SYMBOL), 0x2000_1000);
        assert_eq!(addr(STATICS_END_SYMBOL), 0x2000_1014, "12 + 8 bytes spanned");
        let word = |off: usize| {
            u32::from_le_bytes([
                img.text[off],
                img.text[off + 1],
                img.text[off + 2],
                img.text[off + 3],
            ])
        };
        assert_eq!(word(4), 0x2000_100C + 4, "lib slot 1 -> ITS region + 4");
        assert_eq!(word(8 + 4), 0x2000_1000 + 8, "prog slot 2 -> its region + 8");
        assert_eq!(word(8 + 8), 0x2000_1000, "prog throw/catch -> the EH word");
    }

    #[test]
    fn statics_window_overflow_fails_loud() {
        let prog = obj_arm(
            &[0x70, 0x47, 0x00, 0x00, 0, 0, 0, 0],
            &[
                func("f0", 1, 4),
                undef_sized("__lamella_statics_aaaaaaaa", 0x2000),
            ],
            &[Relocation {
                offset: 4,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
        );
        assert!(matches!(
            link_at_base(&[prog], "f0", 0x100),
            Err(LinkError::StaticsOverflow {
                needed: 0x2000,
                cap: 0x1000
            })
        ));
    }

    #[test]
    fn gc_trim_preserves_the_region_reference_size() {
        let prog = obj_arm(
            &[0x70, 0x47, 0x00, 0x00, 0, 0, 0, 0],
            &[
                func("f0", 1, 8),
                undef_sized("__lamella_statics_aaaaaaaa", 24),
            ],
            &[Relocation {
                offset: 4,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
        );
        let trimmed = garbage_collect(&[prog], "f0");
        let region = trimmed[0]
            .symbols
            .iter()
            .find(|s| s.name == "__lamella_statics_aaaaaaaa")
            .expect("the region reference survives the trim");
        assert!(!region.defined);
        assert_eq!(region.size, 24, "st_size survives the trim");
        let img = link_at_base(&trimmed, "f0", 0x100).unwrap();
        assert!(
            img.symbols
                .iter()
                .any(|(n, _)| n == "__lamella_statics_aaaaaaaa")
        );
    }

    /// A constructed type's static fields are one region, however many objects name it, as large as the largest of them says. The
    /// assemblies' regions stand before it, the entry's first: the exception word is that region's own first word, and a
    /// constructed type's region has no word to spare for it.
    #[test]
    fn a_constructed_types_region_is_laid_once_behind_the_assemblies() {
        const BOX: &str = "__lamella_typestatics_cccccccc.Box`1[System.Int32]";
        let word = |offset: u32, symbol: u32, addend: i32| Relocation {
            offset,
            symbol,
            kind: arm::R_ARM_ABS32,
            addend,
        };
        let lib = obj_arm(
            &[0x70, 0x47, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[func("g", 1, 4), undef_sized(BOX, 12), undef_sized("__lamella_statics_bbbbbbbb", 8)],
            &[word(4, 1, 4), word(8, 2, 0)],
        );
        let prog = obj_arm(
            &[0x70, 0x47, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[
                func("f0", 1, 4),
                undef_sized(BOX, 8),
                undef_sized("__lamella_statics_aaaaaaaa", 12),
                undef("__lamella_eh_tag"),
            ],
            &[word(4, 1, 4), word(8, 2, 8), word(12, 3, 0)],
        );
        let base = 0x100u32;
        let img = link_at_base(&[lib, prog], "f0", base).unwrap();
        let addr = |name: &str| {
            let (_, offset) = img.symbols.iter().find(|(n, _)| n == name).unwrap_or_else(|| panic!("{name} is defined"));
            offset.wrapping_add(base)
        };
        assert_eq!(addr("__lamella_statics_aaaaaaaa"), 0x2000_1000, "the entry's region first");
        assert_eq!(addr(EH_TAG_SYMBOL), 0x2000_1000);
        assert_eq!(addr("__lamella_statics_bbbbbbbb"), 0x2000_100C);
        assert_eq!(addr(BOX), 0x2000_1014, "behind the assemblies' regions");
        assert_eq!(addr(STATICS_END_SYMBOL), 0x2000_1020, "12 bytes, the larger of the two sizes");
        let at = |off: usize| u32::from_le_bytes(img.text[off..off + 4].try_into().unwrap());
        assert_eq!((at(4), at(12 + 4)), (0x2000_1018, 0x2000_1018), "one field, from both objects");
    }

    /// A link that names a constructed type's region and no assembly's: the exception's pair of words still has room of its own.
    #[test]
    fn a_constructed_types_region_never_holds_the_exception() {
        const BOX: &str = "__lamella_typestatics_cccccccc.Box`1[System.Int32]";
        let word = |offset: u32, symbol: u32| Relocation { offset, symbol, kind: arm::R_ARM_ABS32, addend: 0 };
        let prog = obj_arm(
            &[0x70, 0x47, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[func("f0", 1, 4), undef_sized(BOX, 8), undef("__lamella_eh_tag")],
            &[word(4, 1), word(8, 2)],
        );
        let img = link_at_base(&[prog], "f0", 0x100).unwrap();
        let addr = |name: &str| img.symbols.iter().find(|(n, _)| n == name).unwrap().1.wrapping_add(0x100);
        assert_eq!(addr(EH_TAG_SYMBOL), 0x2000_1000);
        assert_eq!(addr(BOX), 0x2000_1008, "past the exception's two words");
    }

    /// The collector's record of a constructed type's region is kept with the code that names the region, and dropped with it: such a
    /// type's object can stand in a library that a program uses for something else, and the record alone would keep the region's RAM.
    #[test]
    fn a_constructed_types_record_lives_with_the_code_that_names_its_region() {
        const BOX: &str = "__lamella_typestatics_cccccccc.Box`1[System.Int32]";
        const RECORD: &str = "__lamella_smtype_cccccccc.Box`1[System.Int32]";
        let mut text = vec![0x70, 0x47, 0, 0, 0x70, 0x47, 0, 0, 0, 0, 0, 0];
        text.extend_from_slice(&smrec_bytes(8, 1));
        let word = |offset: u32| Relocation { offset, symbol: 3, kind: arm::R_ARM_ABS32, addend: 0 };
        let o = obj_arm(
            &text,
            &[func("f0", 1, 4), func("user", 5, 8), weak_data(RECORD, 12, 16), undef_sized(BOX, 8)],
            &[word(8), word(12)],
        );
        let kept = |entry: &str| {
            let trimmed = garbage_collect(core::slice::from_ref(&o), entry);
            let record = trimmed[0].symbols.iter().any(|s| s.defined && s.name == RECORD);
            let img = link_at_base(&trimmed, entry, 0x100).unwrap();
            let laid = |name: &str| img.symbols.iter().any(|(n, _)| n == name);
            (record, laid(BOX), laid(STACKMAP_START_SYMBOL))
        };
        assert_eq!(kept("user"), (true, true, true), "the code names the region, so the collector gets its record");
        assert_eq!(kept("f0"), (false, false, false), "nothing kept names it");
    }

    /// Regions that together pass 4 GiB are refused as too large. Their sizes are the program's to choose, and a sum in 32
    /// bits comes back round to a small one.
    #[test]
    fn statics_past_the_address_space_are_refused_and_do_not_wrap() {
        let text = [0x70, 0x47, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let word = |offset: u32, symbol: u32| Relocation { offset, symbol, kind: arm::R_ARM_ABS32, addend: 0 };
        let o = obj_arm(
            &text,
            &[func("f0", 1, 12), undef_sized("__lamella_statics_aaaaaaaa", 0x7800_0000), undef_sized("__lamella_statics_bbbbbbbb", 0x7800_0000)],
            &[word(4, 1), word(8, 2)],
        );
        let refused = link_with_base_ram(core::slice::from_ref(&o), "f0", Some(0x100), &[], Some((0x2000_0200, 0x1E00)), DataInit::Refused);
        assert!(
            matches!(refused, Err(LinkError::StaticsOverflow { needed: 0xF000_0000, cap: 0x1E00 })),
            "{refused:?}"
        );
    }

    #[test]
    fn stackmap_records_live_and_die_with_their_function() {
        let mut text = vec![0x70, 0x47, 0x00, 0x00, 0x70, 0x47, 0x00, 0x00];
        text.extend_from_slice(&smrec_bytes(4, 1));
        text.extend_from_slice(&smrec_bytes(4, 1));
        let o = obj_arm(
            &text,
            &[
                func("f0", 1, 4),
                func("dead0", 5, 4),
                weak_data("__lamella_smrec_f0", 8, 16),
                weak_data("__lamella_smrec_dead0", 24, 16),
            ],
            &[
                Relocation {
                    offset: 8,
                    symbol: 0,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                },
                Relocation {
                    offset: 24,
                    symbol: 1,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                },
            ],
        );
        let trimmed = garbage_collect(&[o], "f0");
        let names: Vec<&str> = trimmed[0]
            .symbols
            .iter()
            .filter(|s| s.defined)
            .map(|s| s.name.as_str())
            .collect();
        assert!(names.contains(&"__lamella_smrec_f0"), "{names:?}");
        assert!(!names.contains(&"__lamella_smrec_dead0"), "{names:?}");
        assert!(!names.contains(&"dead0"), "{names:?}");
        let img = link_at_base(&trimmed, "f0", 0x100).unwrap();
        assert!(img.symbols.iter().any(|(n, _)| n == "__lamella_smrec_f0"));
    }

    #[test]
    fn stackmap_table_gathers_and_brackets_records() {
        let mut text = vec![0x70, 0x47, 0x00, 0x00];
        text.extend_from_slice(&smrec_bytes(4, 1));
        let o = obj_arm(
            &text,
            &[func("f0", 1, 4), weak_data("__lamella_smrec_f0", 4, 16)],
            &[Relocation {
                offset: 4,
                symbol: 0,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
        );
        let base = 0x100u32;
        let img = link_at_base(&[o], "f0", base).unwrap();
        let addr_of = |name: &str| {
            img.symbols
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, a)| *a)
                .unwrap()
        };
        let start = addr_of(STACKMAP_START_SYMBOL);
        let end = addr_of(STACKMAP_END_SYMBOL);
        let word = |off: u32| {
            let i = off as usize;
            u32::from_le_bytes([img.text[i], img.text[i + 1], img.text[i + 2], img.text[i + 3]])
        };
        assert_eq!(end - start, 8, "count word + one pointer");
        assert_eq!(word(start), 1, "one gathered record");
        let record_addr = word(start + 4);
        assert_eq!(record_addr, base + addr_of("__lamella_smrec_f0"));
        assert_eq!(word(record_addr - base), base | 1);
    }

    #[test]
    fn resolves_an_arm_thumb_call_across_two_objects() {
        let caller = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
            &[func("caller", 1, 6), undef("answer")],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let answer = obj_arm(&[0x2A, 0x20, 0x70, 0x47], &[func("answer", 1, 4)], &[]);
        let img = link(&[caller, answer], "caller").unwrap();
        assert_eq!(img.entry_offset, 0);
        assert_eq!(&img.text[0..4], &[0x00, 0xF0, 0x02, 0xF8]);
        assert!(img.symbols.iter().any(|(n, a)| n == "answer" && *a == 8));
    }

    /// The Thumb bit belongs to FUNCTION symbols. A data, section or untyped symbol whose value
    /// happens to be odd is just an odd address: `.rodata.str1.1` is byte-aligned and mergeable, so
    /// a string constant lands at an odd offset as a matter of course.
    ///
    /// Masking the low bit away and ORing it back is the identity only when the addend is EVEN.
    /// With an odd addend the reference lands ONE BYTE LOW, which for a `core::fmt` template is a
    /// leading NUL -- the formatter reads an empty template and writes nothing.
    ///
    /// Both rows assert the written word is `S + 1` AND that it is EVEN. The evenness is what pins
    /// the fixture: it holds only while `S` is odd, so a layout change that moved the data to an
    /// even address would fail here rather than pass without reproducing anything.
    #[test]
    fn an_odd_addressed_non_function_symbol_does_not_take_the_thumb_bit() {
        let mut text = vec![0x70, 0x47, 0x00, 0x00];
        text.extend_from_slice(&[0, 0, 0, 0]);
        text.extend_from_slice(&[0, 0, 0, 0]);
        text.push(b'.');
        text.extend_from_slice(b"ab\0");
        text.push(b'.');
        text.extend_from_slice(b"cd\0");
        assert_eq!(text.len(), 20);
        let section_sym = Symbol {
            name: "",
            value: 13,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::Section,
            section: SymbolSection::Text,
        };
        let obj = obj_arm(
            &text,
            &[func("f0", 1, 4), section_sym, data("str_pool", 17, 3)],
            &[
                Relocation { offset: 4, symbol: 1, kind: arm::R_ARM_ABS32, addend: 1 },
                Relocation { offset: 8, symbol: 2, kind: arm::R_ARM_ABS32, addend: 1 },
            ],
        );
        let base = 0x0800_0000u32;
        let img = link_at_base(&[obj], "f0", base).unwrap();
        let word = |off: usize| {
            u32::from_le_bytes([
                img.text[off],
                img.text[off + 1],
                img.text[off + 2],
                img.text[off + 3],
            ])
        };
        for (site, symbol_value, what) in [(4usize, 13u32, "section symbol"), (8, 17, "data symbol")]
        {
            assert_eq!(symbol_value % 2, 1, "the fixture places the {what} at an odd address");
            let want = base + symbol_value + 1;
            assert_eq!(word(site), want, "{what} + addend 1 is S + 1, not S");
            assert_eq!(word(site) % 2, 0, "{what} + addend 1 is EVEN -- no Thumb bit on data");
        }
        assert!(img.symbols.iter().any(|(n, a)| n == "f0" && *a == 0));
    }

    #[test]
    fn gc_sections_drops_unreached_functions() {
        let main = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47, 0x70, 0x47],
            &[func("f0", 1, 6), func("unused0", 7, 2), undef("keep")],
            &[Relocation {
                offset: 0,
                symbol: 2,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let lib = obj_arm(
            &[0x70, 0x47, 0x70, 0x47],
            &[func("keep", 1, 2), func("unused1", 3, 2)],
            &[],
        );
        let trimmed = garbage_collect(&[main, lib], "f0");
        let defined: Vec<&str> = trimmed
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| s.defined && !s.name.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(defined.contains(&"f0"), "the entry is kept");
        assert!(defined.contains(&"keep"), "a reached function is kept");
        assert!(!defined.contains(&"unused0"), "an unreached function is dropped");
        assert!(!defined.contains(&"unused1"), "an unreached library function is dropped");
    }

    #[test]
    fn gc_sections_follows_a_reached_descriptor_and_drops_unreached_ones() {
        let obj = obj_arm(
            &[0u8; 16],
            &[
                func("f0", 1, 4),
                func("m", 5, 2),
                func("dead", 7, 2),
                data("__lamella_typedesc_1", 8, 4),
                data("__lamella_typedesc_2", 12, 4),
            ],
            &[
                Relocation { offset: 0, symbol: 3, kind: arm::R_ARM_ABS32, addend: 0 },
                Relocation { offset: 8, symbol: 1, kind: arm::R_ARM_ABS32, addend: 0 },
                Relocation { offset: 12, symbol: 2, kind: arm::R_ARM_ABS32, addend: 0 },
            ],
        );
        let trimmed = garbage_collect(&[obj], "f0");
        let defined: Vec<&str> = trimmed
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| s.defined && !s.name.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(defined.contains(&"f0"), "the entry is kept");
        assert!(defined.contains(&"__lamella_typedesc_1"), "a reached descriptor is kept");
        assert!(defined.contains(&"m"), "a method reached only through a descriptor's reloc is kept");
        assert!(!defined.contains(&"__lamella_typedesc_2"), "an unreached descriptor is dropped");
        assert!(!defined.contains(&"dead"), "a method only an unreached descriptor referenced drops out");
    }

    /// A WORD THAT NAMES ITS TARGET WITHOUT KEEPING IT (`R_LAMELLA_ABS32_IF_KEPT`) is no edge of the
    /// dead-strip, on either machine: its target survives only when something else keeps it, and so
    /// does whatever the target alone references. The word is then the target's address plus its
    /// addend, with no Thumb bit, and 0 when nothing keeps the target. A type descriptor's `Type`
    /// object names the class `Type` objects dispatch as this way.
    #[test]
    fn a_word_that_keeps_nothing_names_its_target_only_when_something_else_keeps_it() {
        const BASE: u32 = 0x1000_0000;
        for machine in [Machine::Arm, Machine::RiscV] {
            let (abs32, if_kept) = match machine {
                Machine::Arm => (arm::R_ARM_ABS32, arm::R_LAMELLA_ABS32_IF_KEPT),
                Machine::RiscV => (riscv::R_RISCV_32, riscv::R_LAMELLA_ABS32_IF_KEPT),
            };
            let symbols = [
                func("f0", u32::from(machine == Machine::Arm), 8),
                data("__lamella_typedesc_1", 8, 8),
                data("__lamella_typedesc_2", 16, 8),
                data("__lamella_typedesc_3", 24, 8),
            ];
            let descriptor = Relocation { offset: 0, symbol: 1, kind: abs32, addend: 0 };
            let class = Relocation { offset: 4, symbol: 2, kind: abs32, addend: 0 };
            let header = Relocation { offset: 8, symbol: 2, kind: if_kept, addend: 4 };
            let base = Relocation { offset: 16, symbol: 3, kind: abs32, addend: 0 };
            for keeps_class in [false, true] {
                let mut relocations = vec![descriptor, header, base];
                if keeps_class {
                    relocations.push(class);
                }
                let object =
                    read_object(&write_relocatable_object(machine, &[0u8; 32], &symbols, &relocations)).unwrap();
                let kept = kept_names(core::slice::from_ref(&object), "f0");
                assert!(kept.contains("__lamella_typedesc_1"), "{machine:?}: the descriptor is reached");
                assert_eq!(
                    kept.contains("__lamella_typedesc_2"),
                    keeps_class,
                    "{machine:?}: the class is kept only when another reference keeps it"
                );
                assert_eq!(
                    kept.contains("__lamella_typedesc_3"),
                    keeps_class,
                    "{machine:?}: and its base with it"
                );
                let image = link_at_base_gc(&[object], "f0", BASE)
                    .unwrap_or_else(|e| panic!("{machine:?}: a word whose target is dropped links: {e:?}"));
                let at = |name: &str| image.symbols.iter().find(|(n, _)| n == name).map(|(_, offset)| *offset);
                let laid = at("__lamella_typedesc_1").expect("the descriptor is laid") as usize;
                let word = u32::from_le_bytes([
                    image.text[laid],
                    image.text[laid + 1],
                    image.text[laid + 2],
                    image.text[laid + 3],
                ]);
                match at("__lamella_typedesc_2") {
                    Some(class_at) => {
                        assert!(keeps_class, "{machine:?}: the class is laid only when kept");
                        assert_eq!(word, BASE + class_at + 4, "{machine:?}: the class's address plus the addend");
                    }
                    None => {
                        assert!(!keeps_class, "{machine:?}: a kept class is laid");
                        assert_eq!(word, 0, "{machine:?}: 0 when nothing keeps the class");
                    }
                }
            }
        }
    }

    /// A managed object for the called-slot rows, written as named parts -- functions with the
    /// functions they call, descriptors with the method each table entry names, and the dispatch
    /// records -- so a row says which method a slot names rather than which offset or index it is.
    /// The builder lays the parts out as the backend does: a descriptor's vtable slots in front of
    /// its words, slot `k` at `-(4 + 4k)`, and each interface entry after the words with its tag in
    /// the word before it.
    struct Managed {
        machine: Machine,
        functions: Vec<(&'static str, Vec<&'static str>)>,
        descriptors: Vec<Descriptor>,
        records: Vec<String>,
        marked: bool,
    }

    /// One descriptor of a [`Managed`] object.
    struct Descriptor {
        name: &'static str,
        slots: Vec<&'static str>,
        interface: Vec<(u32, &'static str)>,
    }

    impl Managed {
        fn new(machine: Machine) -> Managed {
            Managed {
                machine,
                functions: Vec::new(),
                descriptors: Vec::new(),
                records: Vec::new(),
                marked: true,
            }
        }

        fn function(mut self, name: &'static str, calls: &[&'static str]) -> Managed {
            self.functions.push((name, calls.to_vec()));
            self
        }

        fn descriptor(
            mut self,
            name: &'static str,
            slots: &[&'static str],
            interface: &[(u32, &'static str)],
        ) -> Managed {
            self.descriptors.push(Descriptor {
                name,
                slots: slots.to_vec(),
                interface: interface.to_vec(),
            });
            self
        }

        fn calls_slot(mut self, caller: &str, slot: u32, declaring: &str) -> Managed {
            let slot = lamella_elf::dispatch::DispatchSlot::Virtual {
                slot,
                declaring: String::from(declaring),
            };
            self.records
                .push(lamella_elf::dispatch::dispatch_record_name(&slot, caller));
            self
        }

        fn calls_tag(mut self, caller: &str, tag: u32) -> Managed {
            let tag = lamella_elf::dispatch::DispatchSlot::Interface(tag);
            self.records
                .push(lamella_elf::dispatch::dispatch_record_name(&tag, caller));
            self
        }

        fn derives(mut self, descriptor: &str, base: Option<&str>) -> Managed {
            self.records
                .push(lamella_elf::dispatch::hierarchy_record_name(
                    descriptor, base,
                ));
            self
        }

        fn unmarked(mut self) -> Managed {
            self.marked = false;
            self
        }

        fn build(self) -> Object {
            let thumb = u32::from(self.machine == Machine::Arm);
            let (absolute, relative) = match self.machine {
                Machine::Arm => (arm::R_ARM_ABS32, arm::R_LAMELLA_REL_DESC),
                Machine::RiscV => (riscv::R_RISCV_32, riscv::R_LAMELLA_REL_DESC),
            };
            let mut names: Vec<String> = self
                .functions
                .iter()
                .map(|(name, _)| String::from(*name))
                .chain(self.descriptors.iter().map(|d| String::from(d.name)))
                .collect();
            let mut text: Vec<u8> = Vec::new();
            let mut spans: Vec<(u32, u32)> = Vec::new();
            let mut references: Vec<(u32, &'static str, u32, i32)> = Vec::new();
            for (_, calls) in &self.functions {
                let start = text.len() as u32;
                text.extend_from_slice(&[0; 4]);
                for callee in calls {
                    references.push((text.len() as u32, *callee, absolute, 0));
                    text.extend_from_slice(&[0; 4]);
                }
                spans.push((start, text.len() as u32 - start));
            }
            for d in &self.descriptors {
                let start = text.len() as u32;
                for (k, method) in d.slots.iter().enumerate().rev() {
                    let addend = -(4 + 4 * k as i32);
                    references.push((text.len() as u32, *method, relative, addend));
                    text.extend_from_slice(&[0; 4]);
                }
                text.extend_from_slice(&[0; 4]);
                for (tag, method) in &d.interface {
                    text.extend_from_slice(&tag.to_le_bytes());
                    references.push((text.len() as u32, *method, relative, 8));
                    text.extend_from_slice(&[0; 4]);
                }
                spans.push((start, text.len() as u32 - start));
            }
            for (_, target, ..) in &references {
                if !names.iter().any(|n| n == target) {
                    names.push(String::from(*target));
                }
            }
            let functions = self.functions.len();
            let mut symbols: Vec<Symbol> = names
                .iter()
                .enumerate()
                .map(|(i, name)| match spans.get(i) {
                    Some(&(value, size)) => Symbol {
                        name,
                        value: if i < functions { value | thumb } else { value },
                        size,
                        binding: Binding::Global,
                        kind: if i < functions {
                            SymbolType::Func
                        } else {
                            SymbolType::NoType
                        },
                        section: SymbolSection::Text,
                    },
                    None => Symbol {
                        name,
                        value: 0,
                        size: 0,
                        binding: Binding::Global,
                        kind: SymbolType::NoType,
                        section: SymbolSection::Undefined,
                    },
                })
                .collect();
            let mut records = self.records.clone();
            if self.marked {
                records.push(String::from(lamella_elf::dispatch::DISPATCH_RECORDS));
            }
            symbols.extend(records.iter().map(|name| Symbol {
                name,
                value: 0,
                size: 0,
                binding: Binding::Local,
                kind: SymbolType::NoType,
                section: SymbolSection::Text,
            }));
            let relocations: Vec<Relocation> = references
                .iter()
                .map(|&(offset, target, kind, addend)| Relocation {
                    offset,
                    symbol: names.iter().position(|n| n == target).unwrap() as u32,
                    kind,
                    addend,
                })
                .collect();
            read_object(&write_relocatable_object(
                self.machine,
                &text,
                &symbols,
                &relocations,
            ))
            .unwrap()
        }
    }

    /// The names an object list defines.
    fn names_defined_by(objects: &[Object]) -> Vec<String> {
        objects
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| s.defined && !s.name.is_empty())
            .map(|s| s.name.clone())
            .collect()
    }

    /// The symbols a kept descriptor's table entries name: its vtable slots from slot 0, then its
    /// interface entries in the order it lays them.
    fn entries_of(objects: &[Object], descriptor: &str) -> Vec<String> {
        let object = objects
            .iter()
            .find(|o| o.symbols.iter().any(|s| s.defined && s.name == descriptor))
            .expect("the descriptor is kept");
        let d = object
            .symbols
            .iter()
            .find(|s| s.defined && s.name == descriptor)
            .unwrap();
        let mut entries: Vec<(u8, i64, String)> = object
            .relocations
            .iter()
            .filter(|r| r.offset >= d.value && r.offset < d.value + d.size)
            .filter(|r| slots::table_entry(object, r).is_some())
            .map(|r| {
                let (order, key) = match r.addend < 0 {
                    true => (0, -i64::from(r.addend)),
                    false => (1, i64::from(r.offset)),
                };
                (order, key, object.symbols[r.symbol as usize].name.clone())
            })
            .collect();
        entries.sort();
        entries.into_iter().map(|(_, _, name)| name).collect()
    }

    #[test]
    fn the_finalizer_table_pairs_each_allocated_type_with_its_managed_entry() {
        use lamella_elf::dispatch::finalizer_record_name;

        const ITEM: &str = "__lamella_typedesc_item";
        const LEAF: &str = "__lamella_typedesc_leaf";
        const UNUSED: &str = "__lamella_typedesc_unused";
        let base = 0x8000;
        for machine in [Machine::Arm, Machine::RiscV] {
            let mut app = Managed::new(machine)
                .function("main", &[LEAF, "make"])
                .function("make", &[ITEM, LEAF])
                .function("dead", &[UNUSED])
                .function("hidden", &[])
                .function("unused", &[])
                .descriptor(ITEM, &["hidden", "finish"], &[])
                .descriptor(LEAF, &["hidden", "finish", "hidden"], &[])
                .descriptor(UNUSED, &["hidden", "unused"], &[]);
            app.records.extend([
                finalizer_record_name(LEAF, "finish", "main"),
                finalizer_record_name(ITEM, "finish", "make"),
                finalizer_record_name(LEAF, "finish", "make"),
                finalizer_record_name(UNUSED, "unused", "dead"),
            ]);
            let lib = Managed::new(machine).function("finish", &[]).build();
            let objects = [app.build(), lib];
            let once = garbage_collect(&objects, "main");
            let twice = garbage_collect(&once, "main");
            for image in [
                link_at_base_gc(&objects, "main", base).unwrap(),
                link_at_base(&twice, "main", base).unwrap(),
                link_icf(&once, "main", Some(base)).unwrap(),
            ] {
                let at = |name: &str| {
                    image
                        .symbols
                        .iter()
                        .find(|(n, _)| n == name)
                        .unwrap_or_else(|| panic!("missing {name}"))
                        .1
                };
                let start = at("__lamella_finalizers");
                let word = |index: u32| rd32(&image.text, (start + 4 * index) as usize).unwrap();
                assert_eq!(at("__lamella_finalizers_end") - start, 20);
                assert_eq!(word(0), 2);
                // Both classes inherit the same finalizer. The header points
                // past the entire vtable, even when the class adds another slot.
                let entry = (base + at("finish")) | u32::from(machine == Machine::Arm);
                assert_eq!((word(1), word(2)), (base + at(ITEM) + 8, entry));
                assert_eq!((word(3), word(4)), (base + at(LEAF) + 12, entry));
            }
            let plain = link_at_base_gc(&objects, "hidden", base).unwrap();
            assert!(
                !plain
                    .symbols
                    .iter()
                    .any(|(n, _)| n.starts_with("__lamella_finalizers"))
            );
        }
    }

    #[test]
    fn a_startup_helper_cannot_bypass_finalizer_registration() {
        const DESC: &str = "__lamella_typedesc_item";
        let errors = [Machine::Arm, Machine::RiscV].map(|machine| {
            let startup = Managed::new(machine)
                .function("_start", &["helper"])
                .function("helper", &["f0"])
                .build();
            let mut app = Managed::new(machine)
                .function("f0", &[DESC, "lamella_gc_alloc"])
                .function("finish", &[])
                .descriptor(DESC, &["finish"], &[]);
            app.records.push(lamella_elf::dispatch::finalizer_record_name(
                DESC, "finish", "f0",
            ));
            let runtime = Managed::new(machine)
                .function("lamella_start_finalizers", &["f0"])
                .function("lamella_gc_alloc", &[])
                .function("lamella_gc_new", &["lamella_gc_alloc"])
                .build();
            let objects = [startup, app.build(), runtime];
            [link_at_base, link_at_base_gc].map(|link| {
                link(&objects, "_start", 0x8000)
                    .err()
                    .map(|e| alloc::format!("{e}"))
            })
        });
        for error in errors.iter().flatten() {
            let text = error.as_ref().unwrap_or_else(|| panic!("{errors:?}"));
            assert!(
                text.contains("_start") && text.contains("f0") && text.contains("finalizer"),
                "{text}"
            );
        }
    }

    #[test]
    fn finalizable_allocations_register_from_startup_through_cloning() {
        const DESC: &str = "__lamella_typedesc_item";
        const START: &str = "lamella_start_finalizers";
        const NEW: &str = "lamella_gc_new";
        const ALLOC: &str = "lamella_gc_alloc";
        for machine in [Machine::Arm, Machine::RiscV] {
            let mut program = Managed::new(machine)
                .function("f0", &["init", "clone", "plain"])
                .function("init", &[DESC, ALLOC, "constructor"])
                .function("constructor", &[])
                .function("clone", &[ALLOC])
                .function("plain", &[ALLOC])
                .function("finish", &[])
                .descriptor(DESC, &["finish"], &[]);
            program.records.extend([
                lamella_elf::dispatch::finalizer_record_name(DESC, "finish", "init"),
                String::from("__lamella_dynamic_alloc_clone"),
            ]);
            let app = program.build();
            let startup = Managed::new(machine)
                .function("_start", &["f0"])
                .function("other", &["f0"])
                .build();
            let support = Archive {
                members: [
                    ("allocator", ALLOC, &[][..]),
                    ("boot", START, &["f0"][..]),
                    ("new", NEW, &[ALLOC][..]),
                ]
                .into_iter()
                .map(|(name, function, calls)| ArchiveMember {
                    name: String::from(name),
                    object: Managed::new(machine).function(function, calls).build(),
                })
                .collect(),
            };
            let archives = core::slice::from_ref(&support);
            let direct = core::slice::from_ref(&app);
            let embedded = [startup, app.clone()];
            let base = 0x8000;
            assert_eq!(
                link_with_archives(direct, &[], "f0", Some(base)).unwrap_err(),
                LinkError::UndefinedSymbol(String::from(START)),
            );
            let trimmed = garbage_collect(&embedded, "_start");
            for image in [
                link_with_archives(direct, archives, "f0", Some(base)).unwrap(),
                link_with_archives(&embedded, archives, "_start", Some(base)).unwrap(),
                link_with_archives(&trimmed, archives, "_start", Some(base)).unwrap(),
                link_gc_with_archives(&embedded, archives, "_start", Some(base)).unwrap(),
                link_icf_with_archives(&embedded, archives, "_start", Some(base)).unwrap(),
            ] {
                let at = |name: &str| {
                    image
                        .symbols
                        .iter()
                        .find(|(n, _)| n == name)
                        .unwrap_or_else(|| panic!("missing {name}"))
                        .1
                };
                let call = |caller: &str, offset| {
                    let word = rd32(&image.text, (at(caller) + offset) as usize).unwrap();
                    (word - base) & !1
                };
                if image.symbols.iter().any(|(n, _)| n == "_start") {
                    assert_eq!(image.entry_offset, at("_start"));
                    assert_eq!(call("_start", 4), at(START));
                    if image.symbols.iter().any(|(n, _)| n == "other") {
                        assert_eq!(call("other", 4), at("f0"));
                    }
                } else {
                    assert_eq!(image.entry_offset, at(START));
                }
                assert_eq!(call(START, 4), at("f0"));
                assert_eq!(call("init", 8), at(NEW));
                assert_eq!(call("init", 12), at("constructor"));
                assert_eq!(call("clone", 4), at(NEW));
                assert_eq!(call("plain", 4), at(ALLOC));
                assert_eq!(call(NEW, 4), at(ALLOC));
            }
            let plain = garbage_collect(direct, "plain");
            let image = link_with_archives(&plain, archives, "plain", Some(base)).unwrap();
            assert!(!image.symbols.iter().any(|(n, _)| n == START || n == NEW));
        }
    }

    #[test]
    fn only_worker_images_redirect_the_switch_and_the_double_formatter() {
        const DOUBLE: &str = "lamella_double_to_string_impl";
        let base = 0x8000;
        for (machine, switch) in [
            (Machine::Arm, "lamella_thread_switch"),
            (Machine::RiscV, "lamella_thread_switch_riscv"),
        ] {
            // A switch can be defined in the caller's own archive member.
            // The formatter here is imported from another one.
            let scheduler = Managed::new(machine)
                .function("calls", &[switch, DOUBLE])
                .function(switch, &[])
                .function(THREAD_MAIN, &["f0"])
                .function(THREAD_START, &[])
                .function(WORKER_SWITCH, &[switch])
                .function(WORKER_DOUBLE, &[DOUBLE])
                .build();
            let format = Managed::new(machine).function(DOUBLE, &[]).build();
            for threaded in [false, true] {
                let app = Managed::new(machine)
                    .function("f0", if threaded { &["calls", THREAD_START] } else { &["calls"] })
                    .build();
                let objects = [app, scheduler.clone(), format.clone()];
                for image in [
                    link_at_base(&objects, "f0", base).unwrap(),
                    link_gc_with_archives(&objects, &[], "f0", Some(base)).unwrap(),
                    link_icf_with_archives(&objects, &[], "f0", Some(base)).unwrap(),
                ] {
                    let at = |name: &str| image.symbols.iter().find(|(s, _)| s == name).unwrap().1;
                    let call = |caller: &str, offset| {
                        let word = rd32(&image.text, (at(caller) + offset) as usize).unwrap();
                        (word - base) & !1
                    };
                    for (i, native, wrapper) in [(4, switch, WORKER_SWITCH), (8, DOUBLE, WORKER_DOUBLE)] {
                        if threaded {
                            assert_eq!(call("calls", i), at(wrapper));
                            assert_eq!(call(wrapper, 4), at(native));
                        } else {
                            assert_eq!(call("calls", i), at(native));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn only_an_image_with_a_second_thread_waits_for_a_type_initializer() {
        const RUNNING: &str = "__lamella_running_initializer";
        const WAIT: &str = "lamella_initializer_wait";
        let base = 0x8000;
        for machine in [Machine::Arm, Machine::RiscV] {
            let scheduler = Managed::new(machine)
                .function(THREAD_MAIN, &["f0"])
                .function(THREAD_START, &[])
                .function(WAIT, &["turn"])
                .function("turn", &[])
                .build();
            for threaded in [false, true] {
                let app = Managed::new(machine)
                    .function("f0", if threaded { &["access", THREAD_START] } else { &["access"] })
                    .function("access", &[RUNNING])
                    .function(RUNNING, &[])
                    .build();
                let objects = [app, scheduler.clone()];
                for (trimmed, image) in [
                    (false, link_at_base(&objects, "f0", base).unwrap()),
                    (true, link_gc_with_archives(&objects, &[], "f0", Some(base)).unwrap()),
                    (true, link_icf_with_archives(&objects, &[], "f0", Some(base)).unwrap()),
                ] {
                    let at = |name: &str| image.symbols.iter().find(|(s, _)| s == name).map(|(_, at)| *at);
                    let called = rd32(&image.text, (at("access").unwrap() + 4) as usize).unwrap();
                    let answers = if threaded { WAIT } else { RUNNING };
                    assert_eq!(Some((called - base) & !1), at(answers), "{machine:?}, threads: {threaded}");
                    if trimmed {
                        assert_eq!(at("turn").is_some(), threaded, "a program with one thread does not carry the wait");
                    }
                }
            }
        }
    }

    #[test]
    fn the_filter_search_moves_with_a_worker_or_finalizer() {
        const DESC: &str = "__lamella_typedesc_ticket";
        let base = 0x8000;
        for (machine, switch) in [
            (Machine::Arm, "lamella_thread_switch"),
            (Machine::RiscV, "lamella_thread_switch_riscv"),
        ] {
            let scheduler = Managed::new(machine)
                .function(THREAD_MAIN, &["f0"])
                .function(THREAD_START, &[switch])
                .function(START_FINALIZERS, &["f0", switch])
                .function(REGISTER_ALLOCATION, &[])
                .function(WORKER_SWITCH, &[switch])
                .function(switch, &[])
                .build();
            for start in [None, Some(THREAD_START), Some(START_FINALIZERS)] {
                let mut app = Managed::new(machine).function(FILTER_SWITCH, &[WORKER_SWITCH]);
                if start == Some(START_FINALIZERS) {
                    app = app.function("f0", &[DESC]).function("finish", &[]).descriptor(DESC, &["finish"], &[]);
                    app.records.push(lamella_elf::dispatch::finalizer_record_name(
                        DESC, "finish", "f0",
                    ));
                } else {
                    app = app.function("f0", start.as_slice());
                }
                // A program and its libraries can be trimmed before the
                // link sees the archive that supplies the actual switch.
                let mut objects = garbage_collect(&[app.build()], "f0");
                assert_eq!(defines(&objects[0], FILTER_SWITCH), start.is_some());
                let Some(start) = start else { continue };
                objects.push(scheduler.clone());
                for image in [
                    link_at_base(&objects, "f0", base).unwrap(),
                    link_gc_with_archives(&objects, &[], "f0", Some(base)).unwrap(),
                    link_icf_with_archives(&objects, &[], "f0", Some(base)).unwrap(),
                ] {
                    let at = |name: &str| image.symbols.iter().find(|(s, _)| s == name).unwrap().1;
                    let call = |caller: &str, offset| {
                        let word = rd32(&image.text, (at(caller) + offset) as usize).unwrap();
                        (word - base) & !1
                    };
                    assert_eq!(call(start, if start == THREAD_START { 4 } else { 8 }), at(FILTER_SWITCH));
                    assert_eq!(call(FILTER_SWITCH, 4), at(WORKER_SWITCH));
                    assert_eq!(call(WORKER_SWITCH, 4), at(switch));
                }
            }
        }
    }

    #[test]
    fn main_waits_only_when_the_program_starts_workers() {
        const DESC: &str = "__lamella_typedesc_ticket";
        let base = 0x8000;
        for machine in [Machine::Arm, Machine::RiscV] {
            let boot = Managed::new(machine).function("_start", &["f0"]).build();
            let workers = Managed::new(machine)
                .function(THREAD_MAIN, &["f0", "join"])
                .function(THREAD_START, &[])
                .function("join", &[])
                .build();
            let service = Managed::new(machine)
                .function(START_FINALIZERS, &["f0"])
                .function(REGISTER_ALLOCATION, &[])
                .function("__finalizing_lamella_thread_main", &["f0", "private_join"])
                .function("__finalizing_lamella_thread_start", &[])
                .function("private_join", &[])
                .build();
            // A whole archive member can also supply an unrelated helper.
            let plain = Managed::new(machine).function("f0", &["join"]).build();
            let image = link_at_base(&[plain, workers.clone()], "f0", base).unwrap();
            assert_eq!(image.entry_offset, 0);

            for finalize in [false, true] {
                let mut app = Managed::new(machine).function(
                    "f0",
                    if finalize { &[THREAD_START, DESC] } else { &[THREAD_START] },
                );
                if finalize {
                    app = app.function("finish", &[]).descriptor(DESC, &["finish"], &[]);
                    app.records.push(lamella_elf::dispatch::finalizer_record_name(
                        DESC, "finish", "f0",
                    ));
                }
                let mut direct = vec![app.build(), workers.clone()];
                if finalize {
                    direct.push(service.clone());
                }
                let mut embedded = direct.clone();
                embedded.push(boot.clone());
                for image in [
                    link_at_base(&direct, "f0", base).unwrap(),
                    link_at_base(&embedded, "_start", base).unwrap(),
                    link_gc_with_archives(&embedded, &[], "_start", Some(base)).unwrap(),
                    link_icf_with_archives(&embedded, &[], "_start", Some(base)).unwrap(),
                ] {
                    let at = |name: &str| {
                        image
                            .symbols
                            .iter()
                            .find(|(n, _)| n == name)
                            .unwrap_or_else(|| panic!("missing {name}"))
                            .1
                    };
                    let call = |caller: &str, offset| {
                        let word = rd32(&image.text, (at(caller) + offset) as usize).unwrap();
                        (word - base) & !1
                    };
                    let first = if finalize { START_FINALIZERS } else { THREAD_MAIN };
                    if symbol_names(&image).contains(&"_start") {
                        assert_eq!(image.entry_offset, at("_start"));
                        assert_eq!(call("_start", 4), at(first));
                    } else {
                        assert_eq!(image.entry_offset, at(first));
                    }
                    if finalize {
                        assert_eq!(call(START_FINALIZERS, 4), at(THREAD_MAIN));
                    }
                    assert_eq!(call(THREAD_MAIN, 4), at("f0"));
                    let join = if finalize { "private_join" } else { "join" };
                    assert_eq!(call(THREAD_MAIN, 8), at(join));
                    assert_eq!(call("f0", 4), at(THREAD_START));
                }
            }
        }
    }

    #[test]
    fn a_live_finalizer_selects_the_scheduler_with_a_private_place() {
        const DESC: &str = "__lamella_typedesc_item";
        const YIELD: &str = "lamella_thread_yield";
        const SERVICE: &str = "__finalizing_lamella_thread_yield";
        let base = 0x8000;
        for machine in [Machine::Arm, Machine::RiscV] {
            let mut program = Managed::new(machine)
                .function("f0", &[YIELD, "make"])
                .function("make", &[DESC])
                .function("finish", &[YIELD])
                .descriptor(DESC, &["finish"], &[]);
            program
                .records
                .push(lamella_elf::dispatch::finalizer_record_name(
                    DESC, "finish", "make",
                ));
            let app = program.build();
            let runtime = Managed::new(machine)
                .function("lamella_start_finalizers", &["f0"])
                .function("lamella_gc_new", &[])
                .build();
            let ordinary = Managed::new(machine)
                .function(YIELD, &["ordinary_switch"])
                .function("ordinary_switch", &[])
                .build();
            let service = Managed::new(machine)
                .function(SERVICE, &["service_switch"])
                .function("service_switch", &[])
                .build();
            let objects = [app, ordinary, runtime, service];
            let archives = [Archive {
                members: objects[1..]
                    .iter()
                    .map(|o| ArchiveMember {
                        name: o.symbols[0].name.clone(),
                        object: o.clone(),
                    })
                    .collect(),
            }];
            let trimmed = garbage_collect(&objects, "f0");
            let twice = garbage_collect(&trimmed, "f0");
            let direct = &objects[..1];
            for (image, stripped) in [
                (
                    link_with_archives(direct, &archives, "f0", Some(base)).unwrap(),
                    false,
                ),
                (
                    link_with_archives(&objects, &[], "f0", Some(base)).unwrap(),
                    false,
                ),
                (
                    link_with_archives(&twice, &[], "f0", Some(base)).unwrap(),
                    true,
                ),
                (
                    link_gc_with_archives(direct, &archives, "f0", Some(base)).unwrap(),
                    true,
                ),
                (
                    link_icf_with_archives(direct, &archives, "f0", Some(base)).unwrap(),
                    true,
                ),
            ] {
                let at = |name| image_offset(&image, name);
                let first_call = |name| (image_word(&image, at(name) + 4) - base) & !1;
                assert_eq!(first_call("f0"), at(YIELD));
                assert_eq!(first_call("finish"), at(YIELD));
                assert_eq!(first_call(YIELD), at("service_switch"));
                if stripped {
                    assert!(!symbol_names(&image).contains(&"ordinary_switch"));
                }
            }
            assert!(kept_names(&objects, "f0").contains("service_switch"));
            assert!(reachable_without_table_slots(&objects, "f0").contains("service_switch"));
        }
    }

    #[test]
    fn a_dead_finalizer_costs_no_scheduler_storage() {
        const DESC: &str = "__lamella_typedesc_item";
        const YIELD: &str = "lamella_thread_yield";
        for machine in [Machine::Arm, Machine::RiscV] {
            let mut app = Managed::new(machine)
                .function("f0", &[YIELD])
                .function("unused", &[DESC])
                .function("finish", &[])
                .descriptor(DESC, &["finish"], &[]);
            app.records
                .push(lamella_elf::dispatch::finalizer_record_name(
                    DESC, "finish", "unused",
                ));
            let mut service = Managed::new(machine)
                .function("lamella_start_finalizers", &["f0"])
                .function("lamella_gc_new", &[])
                .function("__finalizing_lamella_thread_yield", &[])
                .build();
            service.bss_len = 256;
            let archives = [Archive {
                members: Vec::from([ArchiveMember {
                    name: String::from("service"),
                    object: service,
                }]),
            }];
            let objects = [
                app.build(),
                Managed::new(machine).function(YIELD, &[]).build(),
            ];
            // Only the service needs RAM. A program with no live registration
            // must fit even when the statics window cannot hold that storage.
            let image = link_gc_with_archives_ram(
                &objects,
                &archives,
                "f0",
                &[],
                Some(0x8000),
                (0x1000, 64),
            )
            .unwrap();
            assert!(symbol_names(&image).contains(&YIELD));
            assert!(!symbol_names(&image).contains(&"lamella_start_finalizers"));
            let rooted = link_gc_with_archives_ram(
                &objects,
                &archives,
                "f0",
                &["unused"],
                Some(0x8000),
                (0x1000, 256),
            )
            .unwrap();
            assert!(symbol_names(&rooted).contains(&"lamella_start_finalizers"));
            assert!(symbol_names(&rooted).contains(&"finish"));
        }
    }

    #[test]
    fn the_finalizer_must_have_a_slot_in_the_registered_descriptor() {
        use lamella_elf::dispatch::finalizer_record_name;

        const ITEM: &str = "__lamella_typedesc_item";
        for machine in [Machine::Arm, Machine::RiscV] {
            let mut app = Managed::new(machine).function("main", &[ITEM]);
            app.records
                .push(finalizer_record_name(ITEM, "finish", "main"));
            let make = || Managed::new(machine).descriptor(ITEM, &["finish"], &[]);
            let app = app.build();
            let link = |desc| link_at_base(&[app.clone(), desc], "main", 0x1000);
            assert_eq!(
                link(make().build()).unwrap_err(),
                LinkError::UndefinedSymbol(String::from("finish"))
            );
            let invalid = LinkError::InvalidFinalizer(String::from(ITEM));
            let interface = Managed::new(machine)
                .function("finish", &[])
                .function("other", &[])
                .descriptor(ITEM, &["other"], &[(1, "finish")]);
            assert_eq!(link(interface.build()).unwrap_err(), invalid);
            let mut conflict = Managed::new(machine)
                .function("finish", &[])
                .function("other", &[])
                .descriptor(ITEM, &["finish", "other"], &[]);
            conflict
                .records
                .push(finalizer_record_name(ITEM, "other", "main"));
            assert_eq!(link(conflict.build()).unwrap_err(), invalid);
            for size in [4, 5, 7] {
                let mut truncated = make().function("finish", &[]).build();
                let item = truncated
                    .symbols
                    .iter_mut()
                    .find(|s| s.name == ITEM)
                    .unwrap();
                item.size = size;
                assert_eq!(link(truncated).unwrap_err(), invalid);
            }
        }
    }

    #[test]
    fn the_finalizer_and_object_header_use_the_same_descriptor_definition() {
        const ITEM: &str = "__lamella_typedesc_item";
        for machine in [Machine::Arm, Machine::RiscV] {
            let mut app = Managed::new(machine)
                .function("main", &[ITEM])
                .function("finish", &[]);
            app.records
                .push(lamella_elf::dispatch::finalizer_record_name(
                    ITEM, "finish", "main",
                ));
            let small = Managed::new(machine)
                .descriptor(ITEM, &["finish"], &[])
                .build();
            let mut large = Managed::new(machine)
                .descriptor(ITEM, &["finish", "finish"], &[])
                .build();
            let mut weak = small.clone();
            let weaken = |obj: &mut Object| {
                obj.symbols
                    .iter_mut()
                    .find(|s| s.name == ITEM)
                    .unwrap()
                    .binding = Binding::Weak;
            };
            weaken(&mut weak);
            weaken(&mut large);
            let app = app.build();
            let check = |first, second, offset| {
                let image = link_at_base(&[app.clone(), first, second], "main", 0x1000).unwrap();
                let entry = image
                    .symbols
                    .iter()
                    .find(|(n, _)| n == "__lamella_finalizers")
                    .unwrap()
                    .1;
                let header = rd32(&image.text, 4).unwrap() + offset;
                assert_eq!(rd32(&image.text, entry as usize + 4).unwrap(), header);
            };
            check(large.clone(), small, 4);
            check(weak.clone(), large.clone(), 4);
            check(large, weak, 8);
        }
    }

    /// `Shape` lays two vtable slots, `Shape.ToText` at slot 0 and `Shape.Area` at slot 1, and
    /// `Shape.Area` calls `helper`. The entry `f0` refers to the descriptor, as an allocation does,
    /// and dispatches through each slot of `calls`, declared on `Shape`.
    fn one_shape(machine: Machine, calls: &[u32]) -> Object {
        let mut object = Managed::new(machine)
            .function("f0", &["__lamella_typedesc_shape"])
            .function("Shape.ToText", &[])
            .function("Shape.Area", &["helper"])
            .function("helper", &[])
            .descriptor(
                "__lamella_typedesc_shape",
                &["Shape.ToText", "Shape.Area"],
                &[],
            )
            .derives("__lamella_typedesc_shape", None);
        for &slot in calls {
            object = object.calls_slot("f0", slot, "__lamella_typedesc_shape");
        }
        object.build()
    }

    #[test]
    fn a_late_escape_activates_both_virtual_and_interface_calls() {
        use lamella_elf::dispatch::{
            EXCEPTION_RECORDS, exception_escape_record_name, exception_type_record_name,
        };

        const FAULT: &str = "__lamella_typedesc_fault";
        for machine in [Machine::Arm, Machine::RiscV] {
            let mut app = Managed::new(machine)
                .function("main", &["save", FAULT])
                .function("save", &[])
                .function("dead", &[])
                .function("format", &[])
                .function("read", &[])
                .function("unused", &[])
                .descriptor(FAULT, &["format", "unused"], &[(7, "read"), (8, "format")])
                .calls_slot("main", 0, FAULT)
                .calls_tag("main", 7)
                .calls_tag("main", 8)
                .derives(FAULT, None);
            app.records.extend([
                String::from(EXCEPTION_RECORDS),
                exception_type_record_name(FAULT),
                exception_escape_record_name("dead"),
            ]);
            let mut object = app.build();
            let once = garbage_collect(core::slice::from_ref(&object), "main");
            let twice = garbage_collect(&once, "main");
            let format = alloc::format!("{UNREAD_EXCEPTION_PREFIX}format");
            let read = alloc::format!("{UNREAD_EXCEPTION_PREFIX}read");
            for objects in [&once, &twice] {
                assert_eq!(
                    entries_of(objects, FAULT),
                    [&format[..], UNUSED_SLOT_TRAP, &read, &format]
                );
                let image = link_icf(objects, "main", Some(0x1000)).unwrap();
                let offsets: BTreeSet<_> = [&format[..], &read, UNUSED_SLOT_TRAP]
                    .map(|name| image.symbols.iter().find(|(n, _)| n == name).unwrap().1)
                    .into_iter()
                    .collect();
                assert_eq!(offsets.len(), 3);
            }

            // The walk visits the descriptor before it takes save off
            // its stack. Both kinds of call must reach it on the next pass.
            let record = object.symbols.iter_mut()
                .find(|s| exception_escape_record(&s.name) == Some("dead"))
                .unwrap();
            record.name = exception_escape_record_name("save");
            let kept = garbage_collect(&[object], "main");
            for objects in [&kept, &garbage_collect(&kept, "main")] {
                assert_eq!(
                    entries_of(objects, FAULT),
                    ["format", UNUSED_SLOT_TRAP, "read", "format"]
                );
            }
        }
    }

    /// A SLOT NO KEPT FUNCTION CALLS NAMES THE TRAP, AND ITS METHOD DROPS WITH WHAT ONLY IT CALLED.
    ///
    /// The descriptor keeps both entries, so its layout is the one every call was computed against,
    /// and one shared function that faults stands where `Shape.Area` was.
    #[test]
    fn a_slot_no_kept_function_calls_names_the_trap_and_its_method_drops() {
        for machine in [Machine::Arm, Machine::RiscV] {
            let trimmed = garbage_collect(&[one_shape(machine, &[0])], "f0");
            let kept = names_defined_by(&trimmed);
            assert!(
                kept.iter().any(|n| n == "Shape.ToText"),
                "{machine:?}: slot 0 is called"
            );
            for gone in ["Shape.Area", "helper"] {
                assert!(
                    !kept.iter().any(|n| n == gone),
                    "{machine:?}: {gone} must drop"
                );
            }
            assert_eq!(
                entries_of(&trimmed, "__lamella_typedesc_shape"),
                ["Shape.ToText", UNUSED_SLOT_TRAP],
                "{machine:?}: the descriptor keeps both entries, the uncalled one naming the trap"
            );
            assert_eq!(
                kept.iter().filter(|n| *n == UNUSED_SLOT_TRAP).count(),
                1,
                "{machine:?}: one trap stands in for every uncalled entry"
            );
        }
    }

    /// A CALLED SLOT KEEPS ITS METHOD AND EVERYTHING THAT METHOD CALLS.
    #[test]
    fn a_called_slot_keeps_its_method_and_everything_it_calls() {
        let kept = names_defined_by(&garbage_collect(&[one_shape(Machine::Arm, &[1])], "f0"));
        for name in ["Shape.Area", "helper"] {
            assert!(
                kept.iter().any(|n| n == name),
                "{name} is reached through the called slot"
            );
        }
        assert!(
            !kept.iter().any(|n| n == "Shape.ToText"),
            "slot 0 is not called"
        );
    }

    /// A CALL KEEPS ITS SLOT IN THE DECLARING TYPE AND IN EVERY TYPE DERIVING FROM IT, AND IN NO
    /// OTHER.
    ///
    /// `Circle` derives from `Shape`; `Gadget` derives from neither and happens to number a method at
    /// the same slot. A call through slot 1 declared on `Shape` can reach a `Shape` or a `Circle`,
    /// never a `Gadget`.
    #[test]
    fn a_call_keeps_its_slot_in_the_declaring_type_and_its_derived_types_and_no_other() {
        let object = Managed::new(Machine::Arm)
            .function(
                "f0",
                &[
                    "__lamella_typedesc_shape",
                    "__lamella_typedesc_circle",
                    "__lamella_typedesc_gadget",
                ],
            )
            .function("Shape.ToText", &[])
            .function("Shape.Area", &[])
            .function("Circle.Area", &[])
            .function("Gadget.ToText", &[])
            .function("Gadget.Blink", &[])
            .descriptor(
                "__lamella_typedesc_shape",
                &["Shape.ToText", "Shape.Area"],
                &[],
            )
            .descriptor(
                "__lamella_typedesc_circle",
                &["Shape.ToText", "Circle.Area"],
                &[],
            )
            .descriptor(
                "__lamella_typedesc_gadget",
                &["Gadget.ToText", "Gadget.Blink"],
                &[],
            )
            .derives("__lamella_typedesc_shape", None)
            .derives(
                "__lamella_typedesc_circle",
                Some("__lamella_typedesc_shape"),
            )
            .derives("__lamella_typedesc_gadget", None)
            .calls_slot("f0", 1, "__lamella_typedesc_shape")
            .build();
        let kept = names_defined_by(&garbage_collect(&[object], "f0"));
        for name in ["Shape.Area", "Circle.Area"] {
            assert!(kept.iter().any(|n| n == name), "{name} can answer the call");
        }
        for name in ["Gadget.Blink", "Gadget.ToText", "Shape.ToText"] {
            assert!(!kept.iter().any(|n| n == name), "{name} cannot answer it");
        }
    }

    /// A DESCRIPTOR WHOSE CHAIN IS NOT KNOWN KEEPS EVERY SLOT A KEPT FUNCTION CALLS, AND NO OTHER.
    ///
    /// `Circle` records no base, so it could derive from `Shape`, and a call through slot 1 declared
    /// on `Shape` keeps its override. Nothing calls slot 0, so that entry still names the trap.
    #[test]
    fn a_descriptor_whose_chain_is_unknown_keeps_every_called_slot_and_no_other() {
        let object = Managed::new(Machine::Arm)
            .function("f0", &["__lamella_typedesc_circle"])
            .function("Circle.ToText", &[])
            .function("Circle.Area", &[])
            .descriptor(
                "__lamella_typedesc_circle",
                &["Circle.ToText", "Circle.Area"],
                &[],
            )
            .derives("__lamella_typedesc_shape", None)
            .calls_slot("f0", 1, "__lamella_typedesc_shape")
            .build();
        let trimmed = garbage_collect(&[object], "f0");
        assert_eq!(
            entries_of(&trimmed, "__lamella_typedesc_circle"),
            [UNUSED_SLOT_TRAP, "Circle.Area"]
        );
    }

    /// AN INTERFACE CALL KEEPS THE ENTRY WITH ITS OWN TAG AND NOT THE ONE BESIDE IT.
    #[test]
    fn an_interface_call_keeps_the_entry_with_its_own_tag_and_not_the_next() {
        let object = Managed::new(Machine::Arm)
            .function("f0", &["__lamella_typedesc_sensor"])
            .function("Sensor.Read", &[])
            .function("Sensor.Reset", &[])
            .descriptor(
                "__lamella_typedesc_sensor",
                &[],
                &[(123, "Sensor.Read"), (456, "Sensor.Reset")],
            )
            .derives("__lamella_typedesc_sensor", None)
            .calls_tag("f0", 123)
            .build();
        let trimmed = garbage_collect(&[object], "f0");
        assert_eq!(
            entries_of(&trimmed, "__lamella_typedesc_sensor"),
            ["Sensor.Read", UNUSED_SLOT_TRAP]
        );
    }

    /// A METHOD KEPT ONLY THROUGH A SLOT MAKES THE SLOTS IT CALLS LIVE IN TURN.
    ///
    /// `f0` calls slot 0, and `Shape.ToText`, which answers it, calls slot 1 -- so `Shape.Area` is
    /// kept by a caller the walk reaches only after it has set the descriptor's entries aside.
    #[test]
    fn a_method_kept_only_through_a_slot_makes_the_slots_it_calls_live_in_turn() {
        let object = Managed::new(Machine::Arm)
            .function("f0", &["__lamella_typedesc_shape"])
            .function("Shape.ToText", &[])
            .function("Shape.Area", &["helper"])
            .function("helper", &[])
            .descriptor(
                "__lamella_typedesc_shape",
                &["Shape.ToText", "Shape.Area"],
                &[],
            )
            .derives("__lamella_typedesc_shape", None)
            .calls_slot("f0", 0, "__lamella_typedesc_shape")
            .calls_slot("Shape.ToText", 1, "__lamella_typedesc_shape")
            .build();
        let kept = names_defined_by(&garbage_collect(&[object], "f0"));
        for name in ["Shape.ToText", "Shape.Area", "helper"] {
            assert!(kept.iter().any(|n| n == name), "{name} is kept");
        }
    }

    /// AN OBJECT THAT DOES NOT RECORD ITS DISPATCHES KEEPS EVERY ENTRY OF ITS TABLES.
    #[test]
    fn an_object_that_records_no_dispatches_keeps_every_entry() {
        let object = Managed::new(Machine::Arm)
            .function("f0", &["__lamella_typedesc_shape"])
            .function("Shape.ToText", &[])
            .function("Shape.Area", &[])
            .descriptor(
                "__lamella_typedesc_shape",
                &["Shape.ToText", "Shape.Area"],
                &[],
            )
            .unmarked()
            .build();
        let trimmed = garbage_collect(&[object], "f0");
        assert_eq!(
            entries_of(&trimmed, "__lamella_typedesc_shape"),
            ["Shape.ToText", "Shape.Area"]
        );
    }

    /// ONE MANAGED OBJECT THAT DOES NOT RECORD ITS DISPATCHES TURNS THE ANALYSIS OFF FOR THE WHOLE
    /// LINK, because a function no record describes may dispatch through any entry.
    #[test]
    fn a_managed_object_without_records_keeps_every_entry_of_every_object() {
        let recorded = one_shape(Machine::Arm, &[0]);
        let unrecorded = Managed::new(Machine::Arm)
            .function("elsewhere", &[])
            .descriptor("__lamella_typedesc_other", &["elsewhere"], &[])
            .unmarked()
            .build();
        let trimmed = garbage_collect(&[recorded, unrecorded], "f0");
        assert_eq!(
            entries_of(&trimmed, "__lamella_typedesc_shape"),
            ["Shape.ToText", "Shape.Area"],
            "a function the records do not describe could call slot 1"
        );
    }

    /// THE TRAP SURVIVES A SECOND TRIM AND THE IMAGE LINKS, AND THE TRAP IS ONE FAULTING
    /// INSTRUCTION: Thumb's `udf #0` on ARM, `ebreak` on RISC-V.
    #[test]
    fn the_trap_survives_a_second_trim_and_faults_when_reached() {
        for (machine, fault) in [
            (Machine::Arm, alloc::vec![0x00, 0xde]),
            (Machine::RiscV, alloc::vec![0x73, 0x00, 0x10, 0x00]),
        ] {
            let once = garbage_collect(&[one_shape(machine, &[0])], "f0");
            let twice = garbage_collect(&once, "f0");
            assert_eq!(
                entries_of(&twice, "__lamella_typedesc_shape"),
                ["Shape.ToText", UNUSED_SLOT_TRAP],
                "{machine:?}"
            );
            let image = link_at_base(&twice, "f0", 0x100).expect("the twice-trimmed objects link");
            let (_, trap) = image
                .symbols
                .iter()
                .find(|(name, _)| name == UNUSED_SLOT_TRAP)
                .expect("the image defines the trap");
            let at = (*trap & !1) as usize;
            assert_eq!(
                &image.text[at..at + fault.len()],
                fault.as_slice(),
                "{machine:?}"
            );
        }
    }

    /// THE NAMES A LINK REPORTS AS KEPT ARE THE NAMES THE DEAD-STRIP KEEPS, so a check that reads
    /// them sees what the image carries.
    #[test]
    fn the_kept_names_are_the_names_the_dead_strip_keeps() {
        let object = one_shape(Machine::Arm, &[1]);
        let kept = kept_names(core::slice::from_ref(&object), "f0");
        let stripped = names_defined_by(&garbage_collect(&[object], "f0"));
        for name in ["f0", "Shape.Area", "helper", "__lamella_typedesc_shape"] {
            assert!(
                kept.contains(name) && stripped.iter().any(|n| n == name),
                "{name}"
            );
        }
        assert!(!kept.contains("Shape.ToText"));
        assert!(!stripped.iter().any(|n| n == "Shape.ToText"));
    }

    /// A DESCRIPTOR TWO OBJECTS LAY IS ONE TYPE: ONE COPY NAMING ITS BASE IS ENOUGH, and a copy
    /// that names no base does not cut the chain short.
    #[test]
    fn copies_of_one_descriptor_unite_their_bases() {
        let program = Managed::new(Machine::Arm)
            .function("f0", &["__lamella_typedesc_circle"])
            .function("Circle.ToText", &[])
            .descriptor("__lamella_typedesc_circle", &["Circle.ToText"], &[])
            .derives("__lamella_typedesc_circle", None)
            .calls_slot("f0", 0, "__lamella_typedesc_object")
            .build();
        let library = Managed::new(Machine::Arm)
            .function("Object.ToText", &[])
            .descriptor("__lamella_typedesc_object", &["Object.ToText"], &[])
            .derives("__lamella_typedesc_object", None)
            .derives(
                "__lamella_typedesc_circle",
                Some("__lamella_typedesc_object"),
            )
            .build();
        let kept = names_defined_by(&garbage_collect(&[program, library], "f0"));
        assert!(
            kept.iter().any(|n| n == "Circle.ToText"),
            "a call declared on the base reaches the override"
        );
    }

    /// A METHOD ONLY A TABLE SLOT KEEPS, AND WHAT IT CALLS, ARE NOT REACHED WITHOUT TABLE SLOTS.
    ///
    /// `f0` calls `direct` and references `__lamella_typedesc_1`, whose slots name `slot` (defined
    /// beside it) and `lib_slot` (another object's, so undefined here), and whose base word names
    /// `__lamella_typedesc_2`, whose own slot names `base_slot`. `slot` calls `helper`. The
    /// dead-strip keeps all of them. Without table slots the walk still reaches both descriptors,
    /// but none of the four methods that only a slot keeps.
    #[test]
    fn a_method_only_a_table_slot_keeps_is_not_reached_without_table_slots() {
        let program = obj_arm(
            &[0u8; 24],
            &[
                func("f0", 1, 4),
                func("direct", 5, 2),
                func("slot", 7, 2),
                func("helper", 9, 2),
                data("__lamella_typedesc_1", 12, 12),
                undef("lib_slot"),
                undef("__lamella_typedesc_2"),
            ],
            &[
                Relocation { offset: 0, symbol: 4, kind: arm::R_ARM_ABS32, addend: 0 },
                Relocation { offset: 2, symbol: 1, kind: arm::R_ARM_ABS32, addend: 0 },
                Relocation { offset: 6, symbol: 3, kind: arm::R_ARM_ABS32, addend: 0 },
                Relocation { offset: 12, symbol: 2, kind: arm::R_ARM_ABS32, addend: 0 },
                Relocation { offset: 16, symbol: 5, kind: arm::R_ARM_ABS32, addend: 0 },
                Relocation { offset: 20, symbol: 6, kind: arm::R_ARM_ABS32, addend: 0 },
            ],
        );
        let library = obj_arm(
            &[0u8; 8],
            &[
                func("lib_slot", 1, 2),
                func("base_slot", 3, 2),
                data("__lamella_typedesc_2", 4, 4),
            ],
            &[Relocation { offset: 4, symbol: 1, kind: arm::R_ARM_ABS32, addend: 0 }],
        );
        let objects = [program, library];
        let kept: Vec<String> = garbage_collect(&objects, "f0")
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| s.defined && !s.name.is_empty())
            .map(|s| s.name.clone())
            .collect();
        let reached = reachable_without_table_slots(&objects, "f0");
        for name in ["f0", "direct", "__lamella_typedesc_1", "__lamella_typedesc_2"] {
            assert!(kept.iter().any(|k| k == name), "the dead-strip keeps {name}");
            assert!(reached.contains(name), "{name} is reached without table slots");
        }
        for name in ["slot", "helper", "lib_slot", "base_slot"] {
            assert!(kept.iter().any(|k| k == name), "the dead-strip keeps {name}");
            assert!(!reached.contains(name), "{name} is kept only through a table slot");
        }
    }

    #[test]
    fn gc_uses_one_descriptor_for_all_callers_and_the_finalizer() {
        const ITEM: &str = "__lamella_typedesc_item";
        for machine in [Machine::Arm, Machine::RiscV] {
            let library = |caller, method| {
                let mut lib = Managed::new(machine)
                    .function(caller, &[ITEM])
                    .function(method, &[])
                    .descriptor(ITEM, &[method, "finish"], &[(7, method)]);
                if caller == "second" {
                    lib.records
                        .push(lamella_elf::dispatch::finalizer_record_name(
                            ITEM, "finish", caller,
                        ));
                }
                let mut obj = lib.build();
                obj.symbols
                    .iter_mut()
                    .find(|s| s.name == ITEM)
                    .unwrap()
                    .binding = Binding::Weak;
                obj
            };
            let app = Managed::new(machine)
                .function("main", &[ITEM, "first", "second"])
                .function("read", &[])
                .function("dispose", &[])
                .function("finish", &[])
                .descriptor(ITEM, &["read", "finish"], &[(7, "dispose")])
                .calls_slot("main", 0, ITEM)
                .calls_tag("main", 7)
                .build();
            // A weak definition precedes the strong one. The other library
            // supplies the only record that registers a finalizer.
            let objects = [library("first", "left"), app, library("second", "right")];
            let once = garbage_collect(&objects, "main");
            let twice = garbage_collect(&once, "main");
            for trimmed in [&once, &twice] {
                let names = names_defined_by(trimmed);
                assert_eq!(
                    names.iter().filter(|n| *n == ITEM).count(),
                    1,
                    "{machine:?}"
                );
                assert_eq!(entries_of(trimmed, ITEM), ["read", "finish", "dispose"]);
                assert!(!names.iter().any(|n| n == "left" || n == "right"));
                for lib in [&trimmed[0], &trimmed[2]] {
                    assert_eq!(lib.text.len(), 8);
                    assert_eq!(lib.relocations.len(), 1);
                    let target = &lib.symbols[lib.relocations[0].symbol as usize];
                    assert_eq!(target.name, ITEM);
                    assert!(!target.defined);
                }
            }
            let kept = kept_names(&objects, "main");
            assert!(!kept.contains("left") && !kept.contains("right"));
            let base = 0x8000;
            for image in [
                link_at_base_gc(&objects, "main", base).unwrap(),
                link_at_base(&twice, "main", base).unwrap(),
                link_icf(&objects, "main", Some(base)).unwrap(),
            ] {
                let at = |name: &str| image.symbols.iter().find(|(n, _)| n == name).unwrap().1;
                let first_word = |name| rd32(&image.text, (at(name) + 4) as usize).unwrap();
                for caller in ["main", "first", "second"] {
                    assert_eq!(first_word(caller), base + at(ITEM));
                }
                assert_eq!(first_word("__lamella_finalizers"), base + at(ITEM) + 8);
            }
        }
    }

    #[test]
    fn gc_follows_only_the_first_weak_descriptors_base() {
        const ITEM: &str = "__lamella_typedesc_item";
        const BASE: &str = "__lamella_typedesc_base";
        const OTHER: &str = "__lamella_typedesc_other";
        for machine in [Machine::Arm, Machine::RiscV] {
            let app = Managed::new(machine).function("main", &[ITEM]).build();
            let relative = match machine {
                Machine::Arm => arm::R_LAMELLA_REL_DESC,
                Machine::RiscV => riscv::R_LAMELLA_REL_DESC,
            };
            let copy = |base| {
                let symbols = [weak_data(ITEM, 0, 16), weak_data(base, 16, 16)];
                let edge = Relocation {
                    offset: 12,
                    symbol: 1,
                    kind: relative,
                    addend: 12,
                };
                read_object(&write_relocatable_object(
                    machine,
                    &[0; 32],
                    &symbols,
                    &[edge],
                ))
                .unwrap()
            };
            for (first, second) in [(BASE, OTHER), (OTHER, BASE)] {
                let objects = [app.clone(), copy(first), copy(second)];
                for names in [
                    kept_names(&objects, "main"),
                    reachable_without_table_slots(&objects, "main"),
                ] {
                    assert!(names.contains(first));
                    assert!(!names.contains(second), "{machine:?}");
                }
                let trimmed = garbage_collect(&objects, "main");
                assert_eq!(trimmed[1].text.len(), 32);
                assert!(trimmed[2].text.is_empty() && trimmed[2].relocations.is_empty());
                let image = link_at_base_gc(&objects, "main", 0x8000).unwrap();
                let at = |name: &str| image.symbols.iter().find(|(n, _)| n == name).unwrap().1;
                assert_eq!(
                    rd32(&image.text, (at(ITEM) + 12) as usize),
                    Some(at(first) - at(ITEM))
                );
            }
        }
    }

    #[test]
    fn gc_keeps_conflicting_strong_descriptors_and_unrelated_weak_data() {
        const ITEM: &str = "__lamella_typedesc_item";
        let app = Managed::new(Machine::Arm).function("main", &[ITEM]).build();
        let part = obj_arm(&[0; 8], &[data(ITEM, 0, 4), weak_data("blob", 4, 4)], &[]);
        let objects = [app, part.clone(), part];
        let names = names_defined_by(&garbage_collect(&objects, "main"));
        assert_eq!(names.iter().filter(|n| *n == "blob").count(), 2);
        assert!(matches!(
            link_at_base_gc(&objects, "main", 0x8000),
            Err(LinkError::DuplicateSymbol(name)) if name == ITEM
        ));
    }

    #[test]
    fn thm_movw_movt_roundtrip() {
        for addr in [
            0x0000_0000u32,
            0x1234_5678,
            0xFFFF_FFFF,
            0x1000_0100,
            0xDEAD_BEEF,
            0x0000_F800,
            0x8001_0001,
        ] {
            let mut movw = [0x40u8, 0xF2, 0x00, 0x03];
            let mut movt = [0xC0u8, 0xF2, 0x00, 0x03];
            encode_thm_mov(&mut movw, 0, (addr & 0xFFFF) as u16).unwrap();
            encode_thm_mov(&mut movt, 0, ((addr >> 16) & 0xFFFF) as u16).unwrap();
            let lo = extract_thm_mov(&movw, 0) as u32;
            let hi = extract_thm_mov(&movt, 0) as u32;
            assert_eq!((hi << 16) | lo, addr, "movw/movt roundtrip {addr:#010x}");
            assert_eq!(movw[3] & 0x0F, 0x03, "movw Rd preserved");
            assert_eq!(movt[3] & 0x0F, 0x03, "movt Rd preserved");
            assert_eq!(movw[0] & 0x80, 0x00, "movw opcode preserved");
            assert_eq!(movt[0] & 0x80, 0x80, "movt opcode preserved");
        }
    }

    #[test]
    fn thm_branch_preserves_bl_vs_bw_opcode() {
        let off = 0x1234;
        let mut bl = [0x00u8, 0xF0, 0x00, 0xD0];
        let mut bw = [0x00u8, 0xF0, 0x00, 0x90];
        encode_thm_call(&mut bl, 0, off).unwrap();
        encode_thm_call(&mut bw, 0, off).unwrap();
        assert_eq!(extract_thm_call(&bl, 0), off, "BL offset");
        assert_eq!(extract_thm_call(&bw, 0), off, "B.W offset");
        let bl_hw2 = u16::from_le_bytes([bl[2], bl[3]]);
        let bw_hw2 = u16::from_le_bytes([bw[2], bw[3]]);
        assert_eq!(bl_hw2 & 0x4000, 0x4000, "BL opcode (hw2 bit 14) preserved");
        assert_eq!(bw_hw2 & 0x4000, 0x0000, "B.W opcode (hw2 bit 14) preserved");
    }

    #[test]
    fn gc_sections_remaps_a_reloc_into_the_smallest_covering_span() {
        let obj = obj_arm(
            &[0u8; 12],
            &[
                func("f0", 1, 4),
                data("outer", 4, 8),
                data("__lamella_typedesc_1", 8, 4),
            ],
            &[
                Relocation { offset: 0, symbol: 2, kind: arm::R_ARM_ABS32, addend: 0 },
                Relocation { offset: 8, symbol: 0, kind: arm::R_ARM_ABS32, addend: 0 },
            ],
        );
        let trimmed = garbage_collect(&[obj], "f0");
        let desc = trimmed[0]
            .symbols
            .iter()
            .find(|s| s.name == "__lamella_typedesc_1")
            .expect("the reached descriptor is kept");
        assert!(
            trimmed[0].relocations.iter().any(|r| r.offset == (desc.value & !1)),
            "the descriptor's relocation must land in the descriptor symbol's own copy \
             (offset {:#x}), got {:?}",
            desc.value & !1,
            trimmed[0].relocations.iter().map(|r| r.offset).collect::<Vec<_>>()
        );
    }

    #[test]
    fn gc_sections_keeps_non_descriptor_data_wholesale() {
        let obj = obj_arm(&[0u8; 8], &[func("f0", 1, 4), data("rodata_blob", 4, 4)], &[]);
        let trimmed = garbage_collect(&[obj], "f0");
        let defined: Vec<&str> = trimmed
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| s.defined && !s.name.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(defined.contains(&"f0"), "the entry is kept");
        assert!(defined.contains(&"rodata_blob"), "unreached non-descriptor data is kept wholesale");
    }

    /// CONSTANT BYTES ARE IN THE IMAGE WHERE CODE THAT IS IN IT TAKES THEIR ADDRESS, and a library's other tables are not.
    #[test]
    fn constant_bytes_are_kept_by_the_code_that_takes_their_address() {
        let obj = obj_arm(
            &[0u8; 16],
            &[func("f0", 1, 4), data("__lamella_data_0a0b0c0d_0", 4, 4), data("__lamella_data_0a0b0c0d_1", 8, 8)],
            &[Relocation { offset: 0, symbol: 2, kind: arm::R_ARM_ABS32, addend: 0 }],
        );
        let trimmed = garbage_collect(&[obj], "f0");
        let defined: Vec<&str> = trimmed.iter().flat_map(|o| &o.symbols).filter(|s| s.defined).map(|s| s.name.as_str()).collect();
        assert!(defined.contains(&"__lamella_data_0a0b0c0d_1"), "`f0` refers to it: {defined:?}");
        assert!(!defined.contains(&"__lamella_data_0a0b0c0d_0"), "nothing refers to it: {defined:?}");
    }

    /// DATA KEPT WHOLESALE IS ALSO A REACHABILITY ROOT, OR IT SURVIVES POINTING AT NOTHING.
    ///
    /// The test above pins that unreached non-descriptor data is KEPT. This pins the consequence
    /// that rule has for the WALK: such a symbol carries its relocations with it, so anything it
    /// names must be kept too. A string literal blob holds a relocation to `System.String`'s type
    /// DESCRIPTOR -- and a descriptor is collected by reachability, not kept wholesale -- so without
    /// the seed, the blob survives and its descriptor does not, which is an undefined symbol at
    /// link time.
    ///
    /// **`f0` deliberately does NOT reference either symbol.** That is what makes this the
    /// kept-but-unreached case rather than an ordinary reachable one; with a reference from `f0`
    /// the descriptor would be kept for the wrong reason and the row would pass either way.
    ///
    /// The walk seeds from the same predicate trimming keeps by (`kept_regardless`), so whatever
    /// survives regardless of reachability also roots what it names, without a seed of its own for
    /// each kind of retained data.
    #[test]
    fn data_kept_wholesale_roots_the_descriptor_it_points_at() {
        let obj = obj_arm(
            &[0u8; 16],
            &[
                func("f0", 1, 4),
                data("__lamella_str_0", 4, 4),
                data("__lamella_typedesc_9", 8, 8),
            ],
            &[Relocation { offset: 4, symbol: 2, kind: arm::R_ARM_ABS32, addend: 0 }],
        );
        let trimmed = garbage_collect(&[obj], "f0");
        let defined: Vec<&str> = trimmed
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| s.defined && !s.name.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(defined.contains(&"__lamella_str_0"), "the blob is kept wholesale, as before");
        assert!(
            defined.contains(&"__lamella_typedesc_9"),
            "the descriptor the kept blob points at must be kept too -- otherwise the blob \
             survives with a dangling relocation and the link fails on an undefined symbol. \
             kept: {defined:?}"
        );
    }

    /// The control for the row above: a descriptor NOTHING points at is still collected. Without
    /// this, seeding every kept-wholesale symbol could have degenerated into "keep all descriptors"
    /// and the row above would pass for a reason that costs flash in every image.
    #[test]
    fn an_unreferenced_descriptor_is_still_collected() {
        let obj = obj_arm(
            &[0u8; 16],
            &[
                func("f0", 1, 4),
                data("__lamella_str_0", 4, 4),
                data("__lamella_typedesc_9", 8, 8),
            ],
            &[],
        );
        let trimmed = garbage_collect(&[obj], "f0");
        let defined: Vec<&str> = trimmed
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| s.defined && !s.name.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(defined.contains(&"__lamella_str_0"), "the blob is still kept wholesale");
        assert!(
            !defined.contains(&"__lamella_typedesc_9"),
            "a descriptor nothing references is still collectable -- the seed must root what kept \
             data POINTS AT, not every descriptor. kept: {defined:?}"
        );
    }

    #[test]
    fn two_weak_definitions_resolve_without_conflict() {
        let caller = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
            &[func("caller", 1, 6), undef("helper")],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let weak_a = obj_arm(&[0x2A, 0x20, 0x70, 0x47], &[weak("helper", 1, 4)], &[]);
        let weak_b = obj_arm(&[0x2B, 0x20, 0x70, 0x47], &[weak("helper", 1, 4)], &[]);
        let img =
            link(&[caller, weak_a, weak_b], "caller").expect("two weak defs resolve, no conflict");
        assert!(img.symbols.iter().any(|(n, _)| n == "helper"), "weak helper defined");
    }

    #[test]
    fn a_strong_definition_overrides_a_weak_one() {
        let caller = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
            &[func("caller", 1, 6), undef("helper")],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let weak_h = obj_arm(&[0x2A, 0x20, 0x70, 0x47], &[weak("helper", 1, 4)], &[]);
        let strong_h = obj_arm(&[0x2B, 0x20, 0x70, 0x47], &[func("helper", 1, 4)], &[]);
        let img = link(&[caller, weak_h, strong_h], "caller").expect("strong overrides weak");
        let (_, addr) = img
            .symbols
            .iter()
            .find(|(n, _)| n == "helper")
            .expect("helper defined");
        assert_eq!(
            img.text[(*addr & !1) as usize],
            0x2B,
            "the strong (global) definition wins over the weak one"
        );
    }

    #[test]
    fn resolves_an_arm_abs32_data_reference() {
        let holder = obj_arm(
            &[0, 0, 0, 0],
            &[func("holder", 1, 4), undef("answer")],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
        );
        let answer = obj_arm(&[0x2A, 0x20, 0x70, 0x47], &[func("answer", 1, 4)], &[]);
        let img = link_at_base(&[holder, answer], "holder", 0x8000).unwrap();
        let word = u32::from_le_bytes([img.text[0], img.text[1], img.text[2], img.text[3]]);
        assert_eq!(
            word,
            (0x8000 + 4) | 1,
            "R_ARM_ABS32 = answer's vaddr | Thumb bit"
        );
        let rebuilt = || {
            obj_arm(
                &[0, 0, 0, 0],
                &[func("holder", 1, 4), undef("answer")],
                &[Relocation {
                    offset: 0,
                    symbol: 1,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                }],
            )
        };
        let leaf = obj_arm(&[0x2A, 0x20, 0x70, 0x47], &[func("answer", 1, 4)], &[]);
        assert_eq!(
            link(&[rebuilt(), leaf], "holder").unwrap_err(),
            LinkError::AbsoluteNeedsBase
        );
    }

    #[test]
    fn resolves_a_resident_call_for_ram_injection() {
        let snippet = || {
            obj_arm(
                &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
                &[func("snippet", 1, 6), undef("lamella_gc_alloc")],
                &[Relocation {
                    offset: 0,
                    symbol: 1,
                    kind: arm::R_ARM_THM_CALL,
                    addend: -4,
                }],
            )
        };
        let img = link_at_base_with_residents(
            &[snippet()],
            "snippet",
            0x2000_0000,
            &[("lamella_gc_alloc", 0x2000_0009)],
        )
        .unwrap();
        assert_eq!(&img.text[0..4], &[0x00, 0xF0, 0x02, 0xF8]);
        assert_eq!(
            link_at_base(&[snippet()], "snippet", 0x2000_0000).unwrap_err(),
            LinkError::UndefinedSymbol(String::from("lamella_gc_alloc"))
        );
    }

    #[test]
    fn a_far_resident_call_gets_a_veneer() {
        let snippet = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
            &[func("snippet", 1, 6), undef("lamella_gc_alloc")],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let img = link_at_base_with_residents(
            &[snippet],
            "snippet",
            0x2000_0000,
            &[("lamella_gc_alloc", 0x0800_0001)],
        )
        .unwrap();
        assert_eq!(&img.text[0..4], &[0x00, 0xF0, 0x02, 0xF8]);
        assert_eq!(
            &img.text[8..20],
            &[
                0x01, 0xB4, 0x02, 0x48, 0x84, 0x46, 0x01, 0xBC, 0x60, 0x47, 0x00, 0xBF
            ]
        );
        let literal = u32::from_le_bytes([img.text[20], img.text[21], img.text[22], img.text[23]]);
        assert_eq!(literal, 0x0800_0001);
    }

    #[test]
    fn rejects_objects_targeting_different_machines() {
        let rv = obj(&[0x13, 0x05, 0xa0, 0x02], &[func("a", 0, 4)], &[]);
        let arm = obj_arm(&[0x70, 0x47], &[func("b", 1, 2)], &[]);
        assert_eq!(link(&[rv, arm], "a").unwrap_err(), LinkError::MixedMachines);
    }

    fn exception_object(machine: Machine, caller: bool, carries_object: bool) -> Object {
        let record = |name| Symbol { binding: Binding::Local, ..data(name, 0, 0) };
        let (thumb, kind) = match machine {
            Machine::Arm => (1, arm::R_ARM_ABS32),
            Machine::RiscV => (0, riscv::R_RISCV_32),
        };
        let mut symbols = vec![func(if caller { "main" } else { "raise" }, thumb, 4)];
        let mut relocations = Vec::new();
        if caller {
            symbols.push(undef("raise"));
            relocations.push(Relocation { offset: 0, symbol: 1, kind, addend: 0 });
        }
        symbols.push(record(lamella_elf::dispatch::DISPATCH_RECORDS));
        if carries_object {
            symbols.push(record("__lamella_eh_object_v1"));
        }
        read_object(&write_relocatable_object(machine, &[0; 4], &symbols, &relocations)).unwrap()
    }

    #[test]
    fn exception_formats_must_agree_through_trimming_and_archive_extraction() {
        for machine in [Machine::Arm, Machine::RiscV] {
            for object in [false, true] {
                let caller = exception_object(machine, true, object);
                let compatible = exception_object(machine, false, object);
                let other = exception_object(machine, false, !object);
                let archive = [Archive {
                    members: vec![ArchiveMember { name: String::from("raise.o"), object: other.clone() }],
                }];
                let same = [caller.clone(), compatible];
                let direct = link_at_base(&same, "main", 0).unwrap();
                assert_eq!(link_at_base_gc(&same, "main", 0).unwrap().text, direct.text);
                let unused = link_with_archives(&same, &archive, "main", Some(0)).unwrap();
                assert_eq!(unused.text, direct.text);
                let mut native = same[1].clone();
                native.symbols.retain(|s| s.binding != Binding::Local || s.name.is_empty());
                let support = link_at_base(&[caller.clone(), native], "main", 0).unwrap();
                assert_eq!(support.text, direct.text);

                let mixed = [caller, other];
                let trimmed = garbage_collect(&mixed, "main");
                for result in [
                    link_at_base(&mixed, "main", 0),
                    link_at_base(&[mixed[1].clone(), mixed[0].clone()], "main", 0),
                    link_at_base_gc(&mixed, "main", 0),
                    link_at_base_gc(&trimmed, "main", 0),
                    link_with_archives(&mixed[..1], &archive, "main", Some(0)),
                    link_gc_with_archives(&mixed[..1], &archive, "main", Some(0)),
                ] {
                    let error = result.expect_err("an exception object and a message use different layouts");
                    assert!(alloc::format!("{error}").contains("exception payload"), "{error}");
                }
            }
        }
    }

    #[test]
    fn resolves_an_external_call_across_two_objects() {
        let answer = obj(
            &[0x13, 0x05, 0xa0, 0x02, 0x67, 0x80, 0x00, 0x00],
            &[Symbol {
                name: "answer",
                value: 0,
                size: 8,
                binding: Binding::Global,
                kind: SymbolType::Func,
                section: SymbolSection::Text,
            }],
            &[],
        );
        let caller = obj(
            &[0x97, 0x00, 0x00, 0x00, 0xe7, 0x80, 0x00, 0x00],
            &[
                Symbol {
                    name: "caller",
                    value: 0,
                    size: 8,
                    binding: Binding::Global,
                    kind: SymbolType::Func,
                    section: SymbolSection::Text,
                },
                Symbol {
                    name: "answer",
                    value: 0,
                    size: 0,
                    binding: Binding::Global,
                    kind: SymbolType::NoType,
                    section: SymbolSection::Undefined,
                },
            ],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: riscv::R_RISCV_CALL_PLT,
                addend: 0,
            }],
        );
        let img = link(&[caller, answer], "caller").unwrap();
        assert_eq!(img.entry_offset, 0);
        let auipc = u32::from_le_bytes([img.text[0], img.text[1], img.text[2], img.text[3]]);
        let jalr = u32::from_le_bytes([img.text[4], img.text[5], img.text[6], img.text[7]]);
        assert_eq!(auipc, 0x0000_0097);
        assert_eq!(jalr, 0x0080_80e7);
        assert_eq!(
            &img.text[8..16],
            &[0x13, 0x05, 0xa0, 0x02, 0x67, 0x80, 0x00, 0x00]
        );
    }

    #[test]
    fn resolves_riscv_absolute_hi20_lo12_address_materialization() {
        let loader = obj(
            &[
                0x37, 0x05, 0x00, 0x00,
                0x13, 0x05, 0x05, 0x00,
                0x23, 0x20, 0xa1, 0x00,
                0x67, 0x80, 0x00, 0x00,
            ],
            &[
                Symbol {
                    name: "_start",
                    value: 0,
                    size: 16,
                    binding: Binding::Global,
                    kind: SymbolType::Func,
                    section: SymbolSection::Text,
                },
                Symbol {
                    name: "sym",
                    value: 0,
                    size: 0,
                    binding: Binding::Global,
                    kind: SymbolType::NoType,
                    section: SymbolSection::Undefined,
                },
            ],
            &[
                Relocation { offset: 0, symbol: 1, kind: riscv::R_RISCV_HI20, addend: 0 },
                Relocation { offset: 4, symbol: 1, kind: riscv::R_RISCV_LO12_I, addend: 0 },
                Relocation { offset: 8, symbol: 1, kind: riscv::R_RISCV_LO12_S, addend: 0 },
            ],
        );
        let sym = obj(
            &[0x67, 0x80, 0x00, 0x00],
            &[Symbol {
                name: "sym",
                value: 0,
                size: 4,
                binding: Binding::Global,
                kind: SymbolType::Func,
                section: SymbolSection::Text,
            }],
            &[],
        );
        let img = link_at_base(&[loader, sym], "_start", 0x8000_0000).unwrap();
        let insn = |o: usize| u32::from_le_bytes([img.text[o], img.text[o + 1], img.text[o + 2], img.text[o + 3]]);
        assert_eq!(insn(0), 0x8000_0537, "lui a0, 0x80000");
        assert_eq!(insn(4), 0x0105_0513, "addi a0, a0, 16");
        assert_eq!(insn(8), 0x00a1_2823, "sw a0, 16(sp)");
    }

    #[test]
    fn resolves_a_riscv_rel_desc_data_word() {
        let desc = obj(
            &[0xAA, 0xBB, 0xCC, 0xDD],
            &[Symbol {
                name: "desc",
                value: 0,
                size: 4,
                binding: Binding::Global,
                kind: SymbolType::NoType,
                section: SymbolSection::Text,
            }],
            &[],
        );
        let caller = obj(
            &[0, 0, 0, 0],
            &[
                Symbol {
                    name: "caller",
                    value: 0,
                    size: 4,
                    binding: Binding::Global,
                    kind: SymbolType::Func,
                    section: SymbolSection::Text,
                },
                Symbol {
                    name: "desc",
                    value: 0,
                    size: 0,
                    binding: Binding::Global,
                    kind: SymbolType::NoType,
                    section: SymbolSection::Undefined,
                },
            ],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: riscv::R_LAMELLA_REL_DESC,
                addend: 12,
            }],
        );
        let img = link(&[caller, desc], "caller").unwrap();
        let slot = u32::from_le_bytes([img.text[0], img.text[1], img.text[2], img.text[3]]);
        assert_eq!(slot, 16, "REL_DESC resolves to S + A - P (4 + 12 - 0)");
    }

    #[test]
    fn gc_sections_drops_an_unreferenced_object() {
        let answer = obj(
            &[0x13, 0x05, 0xa0, 0x02, 0x67, 0x80, 0x00, 0x00],
            &[Symbol {
                name: "answer",
                value: 0,
                size: 8,
                binding: Binding::Global,
                kind: SymbolType::Func,
                section: SymbolSection::Text,
            }],
            &[],
        );
        let caller = obj(
            &[0x97, 0x00, 0x00, 0x00, 0xe7, 0x80, 0x00, 0x00],
            &[
                Symbol {
                    name: "caller",
                    value: 0,
                    size: 8,
                    binding: Binding::Global,
                    kind: SymbolType::Func,
                    section: SymbolSection::Text,
                },
                Symbol {
                    name: "answer",
                    value: 0,
                    size: 0,
                    binding: Binding::Global,
                    kind: SymbolType::NoType,
                    section: SymbolSection::Undefined,
                },
            ],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: riscv::R_RISCV_CALL_PLT,
                addend: 0,
            }],
        );
        let unused = obj(
            &[0x13, 0x05, 0x00, 0x00, 0x67, 0x80, 0x00, 0x00],
            &[Symbol {
                name: "unused",
                value: 0,
                size: 8,
                binding: Binding::Global,
                kind: SymbolType::Func,
                section: SymbolSection::Text,
            }],
            &[],
        );
        let full = link(&[caller.clone(), answer.clone(), unused.clone()], "caller").unwrap();
        let gc = link_gc(&[caller, answer, unused], "caller").unwrap();
        assert!(
            gc.text.len() < full.text.len(),
            "gc must drop the unused object's code"
        );
        assert!(gc.symbols.iter().any(|(n, _)| n == "caller"));
        assert!(gc.symbols.iter().any(|(n, _)| n == "answer"));
        assert!(!gc.symbols.iter().any(|(n, _)| n == "unused"));
    }

    #[test]
    fn an_unresolved_call_is_an_error() {
        let caller = obj(
            &[0x97, 0x00, 0x00, 0x00, 0xe7, 0x80, 0x00, 0x00],
            &[
                Symbol {
                    name: "caller",
                    value: 0,
                    size: 8,
                    binding: Binding::Global,
                    kind: SymbolType::Func,
                    section: SymbolSection::Text,
                },
                Symbol {
                    name: "missing",
                    value: 0,
                    size: 0,
                    binding: Binding::Global,
                    kind: SymbolType::NoType,
                    section: SymbolSection::Undefined,
                },
            ],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: riscv::R_RISCV_CALL_PLT,
                addend: 0,
            }],
        );
        assert_eq!(
            link(&[caller], "caller").unwrap_err(),
            LinkError::UndefinedSymbol(String::from("missing"))
        );
    }

    #[test]
    fn gc_drops_an_unreached_functions_intrinsic_demand() {
        let object = obj_arm(
            &[
                0x70, 0x47,
                0x00, 0xF0, 0x00, 0xD0,
                0x70, 0x47,
            ],
            &[
                func("f0", 1, 2),
                func("unreached", 3, 6),
                undef("exotic_intrinsic"),
            ],
            &[Relocation {
                offset: 2,
                symbol: 2,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );

        assert_eq!(
            link(core::slice::from_ref(&object), "f0").unwrap_err(),
            LinkError::UndefinedSymbol(String::from("exotic_intrinsic")),
            "a plain link demands even a dead function's intrinsic"
        );

        let trimmed = garbage_collect(core::slice::from_ref(&object), "f0");
        let names: Vec<&str> = trimmed
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| !s.name.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(names.contains(&"f0"), "the entry survives");
        assert!(!names.contains(&"unreached"), "the unreached function is dropped");
        assert!(
            !names.contains(&"exotic_intrinsic"),
            "its intrinsic demand drops with it -- the image demands only the reached set"
        );
        assert!(
            link_gc(core::slice::from_ref(&object), "f0").is_ok(),
            "so the gc link resolves with no intrinsic supplied"
        );
    }

    #[test]
    fn archive_members_are_pulled_on_demand() {
        let main = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
            &[func("main", 1, 6), undef("answer")],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let answer = ArchiveMember {
            name: String::from("answer.o"),
            object: obj_arm(&[0x2A, 0x20, 0x70, 0x47], &[func("answer", 1, 4)], &[]),
        };
        let unused = ArchiveMember {
            name: String::from("unused.o"),
            object: obj_arm(&[0x00, 0x20, 0x70, 0x47], &[func("unused", 1, 4)], &[]),
        };
        let archive = Archive {
            members: Vec::from([answer, unused]),
        };
        let img = link_with_archives(&[main], &[archive], "main", None).unwrap();
        assert!(img.symbols.iter().any(|(n, _)| n == "answer"));
        assert!(
            !img.symbols.iter().any(|(n, _)| n == "unused"),
            "an archive member nothing references must not be pulled"
        );
    }

    /// `hook` defined in one archive member and calling `helper` in another, beside an entry
    /// `main` that references neither -- the shape of a board's startup hook, which the image's
    /// startup calls from outside the link.
    fn hook_and_archive() -> (Object, Archive) {
        let main = obj_arm(&[0x2A, 0x20, 0x70, 0x47], &[func("main", 1, 4)], &[]);
        let hook = ArchiveMember {
            name: String::from("hook.o"),
            object: obj_arm(
                &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
                &[func("hook", 1, 6), undef("helper")],
                &[Relocation {
                    offset: 0,
                    symbol: 1,
                    kind: arm::R_ARM_THM_CALL,
                    addend: -4,
                }],
            ),
        };
        let helper = ArchiveMember {
            name: String::from("helper.o"),
            object: obj_arm(&[0x00, 0x20, 0x70, 0x47], &[func("helper", 1, 4)], &[]),
        };
        let archive = Archive {
            members: Vec::from([hook, helper]),
        };
        (main, archive)
    }

    fn symbol_names(image: &LinkedImage) -> Vec<&str> {
        image.symbols.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// AN OPTIONAL ROOT IS PULLED FROM ITS ARCHIVE AND SURVIVES THE DEAD-STRIP, AND SO DOES WHAT IT
    /// CALLS. Nothing references `hook`, so without the root neither it nor `helper` is linked.
    #[test]
    fn an_optional_root_is_pulled_from_its_archive_and_kept_with_what_it_calls() {
        const RAM: (u32, u32) = (0x2000_1000, 0x1000);
        let (main, archive) = hook_and_archive();
        let rooted =
            link_gc_with_archives_ram(&[main], &[archive], "main", &["hook"], Some(0x1000), RAM)
                .unwrap();
        assert!(symbol_names(&rooted).contains(&"hook"), "the root's member is pulled and kept");
        assert!(symbol_names(&rooted).contains(&"helper"), "and so is the function the root calls");

        let (main, archive) = hook_and_archive();
        let plain =
            link_gc_with_archives_ram(&[main], &[archive], "main", &[], Some(0x1000), RAM).unwrap();
        assert!(
            !symbol_names(&plain).iter().any(|&name| name == "hook" || name == "helper"),
            "without the root nothing references either, so neither is linked"
        );
    }

    /// AN OPTIONAL ROOT THAT NOTHING DEFINES IS NOT AN ERROR, AND THE LINK COMES OUT UNCHANGED: the
    /// same text and the same symbols as a link that never named it.
    #[test]
    fn an_optional_root_nothing_defines_leaves_the_link_unchanged() {
        const RAM: (u32, u32) = (0x2000_1000, 0x1000);
        let (main, archive) = hook_and_archive();
        let named =
            link_gc_with_archives_ram(&[main], &[archive], "main", &["absent"], Some(0x1000), RAM)
                .expect("an optional root that nothing defines is not an error");
        let (main, archive) = hook_and_archive();
        let plain =
            link_gc_with_archives_ram(&[main], &[archive], "main", &[], Some(0x1000), RAM).unwrap();
        assert_eq!(named.text, plain.text);
        assert_eq!(named.symbols, plain.symbols);
    }

    #[test]
    fn a_local_section_symbol_resolves_within_its_object() {
        let section = Symbol {
            name: "",
            value: 4,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::NoType,
            section: SymbolSection::Text,
        };
        let obj = obj_arm(
            &[0, 0, 0, 0, 0x0D, 0xF0, 0xFE, 0xCA],
            &[func("f", 1, 4), section],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
        );
        let img = link_with_archives(&[obj], &[], "f", Some(0x1000)).unwrap();
        assert_eq!(
            u32::from_le_bytes([img.text[0], img.text[1], img.text[2], img.text[3]]),
            0x1000 + 4,
        );
    }

    /// AND THE DEAD-STRIP MUST NOT MOVE THE BYTES OF THE SECTION IT ADDRESSES. The nameless symbol's
    /// value plus the relocation's addend is an offset into the section as it was LAID OUT; a
    /// symbol-granularity re-layout invalidates it and there is no name to re-resolve through, so
    /// the trim keeps that input section whole.
    ///
    /// The `dead` function is the control in the other direction: it shares the section, so a body
    /// nothing calls survives HERE, where it would be stripped from a section of its own. That is
    /// the cost of the rule and it is asserted rather than left as a claim.
    #[test]
    fn a_section_addressed_through_a_nameless_symbol_is_kept_whole() {
        let section = Symbol {
            name: "",
            value: 4,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::NoType,
            section: SymbolSection::Text,
        };
        let obj = obj_arm(
            &[
                0, 0, 0, 0,
                0x0D, 0xF0, 0xFE, 0xCA,
                0x70, 0x47,
            ],
            &[func("f", 1, 8), section, func("dead", 9, 2)],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
        );
        let img = link_at_base_gc(core::slice::from_ref(&obj), "f", 0x1000)
            .expect("an object with a section-relative relocation must still link through the gc path");
        assert_eq!(
            u32::from_le_bytes(img.text[0..4].try_into().unwrap()),
            0x1000 + 4,
            "the section-relative word must still address the constant at blob offset 4"
        );
        assert!(
            img.symbols.iter().any(|(n, _)| n == "dead"),
            "the section is kept WHOLE, so even its unreached body survives -- the cost of the rule"
        );
    }

    #[test]
    fn a_transitively_needed_member_is_pulled() {
        let main = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
            &[func("main", 1, 6), undef("a")],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let a = ArchiveMember {
            name: String::from("a.o"),
            object: obj_arm(
                &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
                &[func("a", 1, 6), undef("b")],
                &[Relocation {
                    offset: 0,
                    symbol: 1,
                    kind: arm::R_ARM_THM_CALL,
                    addend: -4,
                }],
            ),
        };
        let b = ArchiveMember {
            name: String::from("b.o"),
            object: obj_arm(&[0x2A, 0x20, 0x70, 0x47], &[func("b", 1, 4)], &[]),
        };
        let archive = Archive {
            members: Vec::from([a, b]),
        };
        let img = link_with_archives(&[main], &[archive], "main", None).unwrap();
        assert!(img.symbols.iter().any(|(n, _)| n == "a"));
        assert!(img.symbols.iter().any(|(n, _)| n == "b"));
    }

    /// `main`: push; bl f; bl g; pop; then `abs_targets` data words, each an R_ARM_ABS32 to a named
    /// function (taking its address). Returns the object.
    fn icf_main(abs_targets: &[u32]) -> Object {
        let mut text: Vec<u8> = Vec::from([
            0x00, 0xB5, 0x00, 0xF0, 0x00, 0xD0, 0x00, 0xF0, 0x00, 0xD0, 0x00, 0xBD,
        ]);
        let mut relocs = Vec::from([
            Relocation {
                offset: 2,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            },
            Relocation {
                offset: 6,
                symbol: 2,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            },
        ]);
        for &sym in abs_targets {
            let offset = text.len() as u32;
            text.extend_from_slice(&[0, 0, 0, 0]);
            relocs.push(Relocation {
                offset,
                symbol: sym,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            });
        }
        let size = text.len() as u32;
        obj_arm(
            &text,
            &[func("main", 1, size), undef("f"), undef("g")],
            &relocs,
        )
    }

    #[test]
    fn icf_folds_identical_functions() {
        let body = &[0x15, 0x20, 0x70, 0x47];
        let f = obj_arm(body, &[func("f", 1, 4)], &[]);
        let g = obj_arm(body, &[func("g", 1, 4)], &[]);
        let icf = link_icf(&[icf_main(&[]), f.clone(), g.clone()], "main", None).unwrap();
        let gc = link_gc(&[icf_main(&[]), f, g], "main").unwrap();
        let addr = |img: &LinkedImage, n: &str| img.symbols.iter().find(|(s, _)| s == n).unwrap().1;
        assert_eq!(addr(&icf, "f"), addr(&icf, "g"), "g folds into f");
        assert!(
            icf.text.len() < gc.text.len(),
            "ICF must drop the duplicate function copy"
        );
    }

    #[test]
    fn icf_keeps_address_taken_functions_distinct() {
        let body = &[0x15, 0x20, 0x70, 0x47];
        let f = obj_arm(body, &[func("f", 1, 4)], &[]);
        let g = obj_arm(body, &[func("g", 1, 4)], &[]);
        let main = icf_main(&[1, 2]);
        let icf = link_icf(&[main, f, g], "main", Some(0x8000)).unwrap();
        let addr = |n: &str| icf.symbols.iter().find(|(s, _)| s == n).unwrap().1;
        assert_ne!(
            addr("f"),
            addr("g"),
            "address-taken functions must keep distinct identities"
        );
    }

    /// A WEAKLY DUPLICATED FUNCTION MUST NOT FOLD INTO ITSELF. `compiler_builtins` re-defines its
    /// `__aeabi_*` helpers weak in several archive members, so one name can arrive twice with
    /// byte-identical bodies. Grouping those by fingerprint yields the fold pair `(dup, dup)`, and
    /// dropping `dup` from the keep set then deletes BOTH copies -- an "optimization" that erases
    /// the function. The control is the SAME objects under `link_gc`: it links, so this row is
    /// about folding rather than about the fixture.
    #[test]
    fn a_weakly_duplicated_identical_function_is_not_folded_out_of_existence() {
        let body = &[0x15, 0x20, 0x70, 0x47];
        let main = obj_arm(
            &[0x00, 0xB5, 0x00, 0xF0, 0x00, 0xD0, 0x00, 0xBD],
            &[func("main", 1, 8), undef("dup")],
            &[Relocation {
                offset: 2,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let one = obj_arm(body, &[weak("dup", 1, 4)], &[]);
        let two = obj_arm(body, &[weak("dup", 1, 4)], &[]);
        let inputs = [main, one, two];
        assert!(
            link_gc(&inputs, "main").is_ok(),
            "the control must link -- otherwise the fixture is what is wrong"
        );
        let icf = link_icf(&inputs, "main", None);
        assert!(
            icf.as_ref().is_ok_and(|i| i.symbols.iter().any(|(n, _)| n == "dup")),
            "the fold path must keep a definition of `dup`; got {icf:?}"
        );
    }

    /// replace it with the positive claim once the path learned about data. This is that
    /// replacement.
    ///
    /// The `link_at_base` control is kept for the reason it was written: it makes the claim about
    /// the PATH rather than about the fixture, in both directions.
    #[test]
    fn the_gc_and_icf_path_links_a_reference_to_a_data_symbol() {
        let text = [0x15, 0x20, 0x70, 0x47, 0, 0, 0, 0];
        let main = obj_arm(
            &text,
            &[func("main", 1, 8), data("desc", 8, 4)],
            &[Relocation {
                offset: 4,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
        );
        let plain = link_at_base(core::slice::from_ref(&main), "main", 0x8000);
        assert!(
            plain.is_ok(),
            "the control must link -- otherwise the fixture is what is wrong, not the path"
        );
        for (label, linked) in [
            (
                "gc",
                link_gc_with_archives(core::slice::from_ref(&main), &[], "main", Some(0x8000)),
            ),
            (
                "icf",
                link_icf_with_archives(core::slice::from_ref(&main), &[], "main", Some(0x8000)),
            ),
        ] {
            let image = linked.unwrap_or_else(|e| panic!("the {label} path must link: {e:?}"));
            let desc = image
                .symbols
                .iter()
                .find(|(n, _)| n == "desc")
                .unwrap_or_else(|| panic!("the {label} image must define `desc`"))
                .1;
            let word = u32::from_le_bytes(image.text[4..8].try_into().unwrap());
            assert_eq!(
                word,
                0x8000 + desc,
                "the {label} image's ABS32 word must hold `desc`'s address"
            );
        }
    }

    /// A DEFINED SYMBOL WITH NO `st_size` SURVIVES THE DEAD-STRIP WITH ITS SECTION, OR NOT AT ALL.
    /// A size-less symbol owns no bytes of its own, so the trim keeps it only by keeping its whole
    /// input section; in an object that records no sections it is dropped, and the link then names it
    /// as undefined.
    ///
    /// The second half is pinned because that failure READS LIKE A MISSING DEFINITION and is not
    /// one. The `link_at_base` control links the same objects, so the row is about the dead-strip and
    /// not about the fixture.
    #[test]
    fn a_symbol_with_no_size_is_kept_with_its_section_or_not_at_all() {
        let main = obj_arm(
            &[0x00, 0xB5, 0x00, 0xF0, 0x00, 0xD0, 0x00, 0xBD],
            &[func("main", 1, 8), undef("shim")],
            &[Relocation {
                offset: 2,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let unsized_shim = obj_arm(&[0x70, 0x47], &[func("shim", 1, 0)], &[]);
        let sized_shim = obj_arm(&[0x70, 0x47], &[func("shim", 1, 2)], &[]);
        assert!(
            link_at_base(&[main.clone(), unsized_shim.clone()], "main", 0x8000).is_ok(),
            "the control must link the size-less symbol -- the ordinary link never trims"
        );
        let kept = link_gc(&[main.clone(), unsized_shim.clone()], "main")
            .expect("a size-less definition read from a file survives with its section");
        let shim = kept
            .symbols
            .iter()
            .find(|(n, _)| n == "shim")
            .expect("`shim` is kept")
            .1;
        assert_eq!(
            kept.text[(shim & !1) as usize..(shim & !1) as usize + 2],
            [0x70, 0x47],
            "the section's bytes come with it"
        );
        let mut sectionless = unsized_shim;
        sectionless.input_sections.clear();
        let refused = link_gc(&[main.clone(), sectionless], "main");
        assert!(
            matches!(&refused, Err(LinkError::UndefinedSymbol(n)) if n == "shim"),
            "without a recorded section, a size-less definition does not survive; got {refused:?}"
        );
        assert!(
            link_gc(&[main, sized_shim], "main").is_ok(),
            "the same shim with st_size links"
        );
    }

    /// A REACHED **LOCAL** BODY'S OWN CALLS ARE FOLLOWED. `trim_object` keeps a symbol by NAME with
    /// no binding test, so a local function whose name is reached survives; the walk therefore has
    /// to follow its relocations too, or the trim keeps a body whose callee it just dropped.
    ///
    /// Nothing had exercised this because the only objects ever dead-stripped were the backend's
    /// own, where every body is Global. An ARCHIVE member is full of internal-linkage Rust bodies,
    /// and `link_gc_with_archives` is what began trimming those.
    #[test]
    fn a_reached_local_bodys_own_calls_are_rooted() {
        let mut helper = func("helper", 9, 8);
        helper.binding = Binding::Local;
        let caller = obj_arm(
            &[
                0x00, 0xB5, 0x00, 0xF0, 0x00, 0xD0, 0x00, 0xBD,
                0x00, 0xB5, 0x00, 0xF0, 0x00, 0xD0, 0x00, 0xBD,
            ],
            &[func("main", 1, 8), helper, undef("leaf")],
            &[
                Relocation {
                    offset: 2,
                    symbol: 1,
                    kind: arm::R_ARM_THM_CALL,
                    addend: -4,
                },
                Relocation {
                    offset: 10,
                    symbol: 2,
                    kind: arm::R_ARM_THM_CALL,
                    addend: -4,
                },
            ],
        );
        let leaf = obj_arm(&[0x70, 0x47], &[func("leaf", 1, 2)], &[]);
        let image = link_gc(&[caller, leaf], "main").expect("the local body's callee must survive");
        assert!(
            image.symbols.iter().any(|(n, _)| n == "leaf"),
            "`leaf` is reached only through a LOCAL caller and must still be kept"
        );
    }

    /// The archive-pulling twins resolve an undefined symbol from a member exactly as
    /// [`link_with_archives`] does, so a fold measurement and a production measurement can be taken
    /// on the SAME input set.
    #[test]
    fn the_fold_path_pulls_archive_members_on_demand() {
        let body = &[0x15, 0x20, 0x70, 0x47];
        let archive = Archive {
            members: alloc::vec![
                ArchiveMember {
                    name: String::from("f.o"),
                    object: obj_arm(body, &[func("f", 1, 4)], &[]),
                },
                ArchiveMember {
                    name: String::from("g.o"),
                    object: obj_arm(body, &[func("g", 1, 4)], &[]),
                },
            ],
        };
        let main = icf_main(&[]);
        assert!(
            link_gc(core::slice::from_ref(&main), "main").is_err(),
            "without the archive there is no `f` -- the control for the two below"
        );
        let objects = core::slice::from_ref(&main);
        let archives = core::slice::from_ref(&archive);
        for pulled in [
            link_gc_with_archives(objects, archives, "main", None),
            link_icf_with_archives(objects, archives, "main", Some(0x8000)),
        ] {
            let image = pulled.expect("the archive member resolves `f`");
            assert!(image.symbols.iter().any(|(n, _)| n == "f"));
        }
    }


    /// Two objects that each carry `.debug_info` + `.debug_abbrev`, the second's contributions
    /// landing at NON-ZERO offsets -- the case that separates a real concatenation from a naive
    /// "copy the first one and hope" pass. `dead` is unreferenced by any code, so a `--gc-sections`
    /// link strips it while the plain link keeps it.
    fn debug_pair() -> [Object; 2] {
        [
            debug_obj(
                Machine::RiscV,
                &[0u8; 8],
                &[("_start", 0, 4), ("dead", 4, 4)],
                &[
                    (
                        ".debug_info",
                        &[0u8; 12],
                        &[
                            (0, DTarget::Section(".debug_abbrev")),
                            (4, DTarget::Code("_start")),
                            (8, DTarget::Code("dead")),
                        ],
                    ),
                    (".debug_abbrev", &[0xAAu8; 8], &[]),
                ],
            ),
            debug_obj(
                Machine::RiscV,
                &[0u8; 4],
                &[("helper", 0, 4)],
                &[
                    (
                        ".debug_info",
                        &[0u8; 4],
                        &[(0, DTarget::Section(".debug_abbrev"))],
                    ),
                    (".debug_abbrev", &[0xBBu8; 4], &[]),
                ],
            ),
        ]
    }

    #[test]
    fn carried_debug_sections_concatenate_by_name_across_objects() {
        let image = link_at_base(&debug_pair(), "_start", 0x2000).unwrap();
        let named = |n: &str| {
            image
                .debug_sections
                .iter()
                .find(|(s, _)| s == n)
                .map(|(_, d)| d.clone())
                .unwrap()
        };
        assert_eq!(named(".debug_info").len(), 12 + 4);
        let abbrev = named(".debug_abbrev");
        assert_eq!(abbrev.len(), 8 + 4);
        assert_eq!(&abbrev[..8], &[0xAA; 8], "first object's bytes lead");
        assert_eq!(&abbrev[8..], &[0xBB; 4], "second object's follow");
    }

    #[test]
    fn a_debug_reference_to_another_debug_section_is_section_relative() {
        let image = link_at_base(&debug_pair(), "_start", 0x2000).unwrap();
        assert_eq!(debug_word(&image, ".debug_info", 0), 0);
        assert_eq!(debug_word(&image, ".debug_info", 12), 8);
    }

    #[test]
    fn a_debug_reference_to_code_carries_the_load_address() {
        let image = link_at_base(&debug_pair(), "_start", 0x2000).unwrap();
        assert_eq!(debug_word(&image, ".debug_info", 4), 0x2000);
        assert_eq!(debug_word(&image, ".debug_info", 8), 0x2004);
    }

    #[test]
    fn a_debug_address_never_takes_the_thumb_bit() {
        let obj = debug_obj(
            Machine::Arm,
            &[0u8; 4],
            &[("_start", 1, 4)],
            &[(".debug_info", &[0u8; 4], &[(0, DTarget::Code("_start"))])],
        );
        let image = link_at_base(&[obj], "_start", 0x2000).unwrap();
        assert_eq!(debug_word(&image, ".debug_info", 0), 0x2000);
    }

    #[test]
    fn an_object_without_debug_info_produces_no_debug_sections() {
        let objects = [obj(&[0x13, 0x05, 0xa0, 0x02], &[func("_start", 0, 4)], &[])];
        let image = link_at_base(&objects, "_start", 0x2000).unwrap();
        assert!(image.debug_sections.is_empty());
    }

    #[test]
    fn gc_sections_does_not_keep_a_function_alive_through_a_debug_reference() {
        let kept = garbage_collect(&debug_pair(), "_start");
        let names: Vec<&str> = kept
            .iter()
            .flat_map(|o| &o.symbols)
            .filter(|s| s.defined && !s.name.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(names.contains(&"_start"), "the entry survives");
        assert!(
            !names.contains(&"dead"),
            "a debug reference must not resurrect dead code"
        );
    }

    #[test]
    fn gc_sections_tombstones_a_debug_reference_to_stripped_code() {
        let image = link_at_base_gc(&debug_pair(), "_start", 0x2000).unwrap();
        assert_eq!(debug_word(&image, ".debug_info", 4), 0x2000);
        assert_eq!(debug_word(&image, ".debug_info", 8), u32::MAX);
    }

    #[test]
    fn a_dead_entry_in_a_dwarf4_range_or_location_list_is_an_empty_pair() {
        for section in [".debug_ranges", ".debug_loc"] {
            let obj = debug_obj(
                Machine::RiscV,
                &[0u8; 8],
                &[("_start", 0, 4), ("dead", 4, 4)],
                &[(
                    section,
                    &[0u8; 8],
                    &[(0, DTarget::Code("dead")), (4, DTarget::Code("dead"))],
                )],
            );
            let image = link_at_base_gc(&[obj], "_start", 0x2000).unwrap();
            assert_eq!(debug_word(&image, section, 0), 1, "{section}: begin");
            assert_eq!(debug_word(&image, section, 4), 1, "{section}: end");
        }
    }

    #[test]
    fn a_debug_reference_does_not_copy_its_target_twice_across_two_trims() {
        let obj = debug_obj(
            Machine::RiscV,
            &[0x13, 0x05, 0xa0, 0x02],
            &[("_start", 0, 4)],
            &[(".debug_info", &[0u8; 4], &[(0, DTarget::Code("_start"))])],
        );
        let once = link_at_base_gc(core::slice::from_ref(&obj), "_start", 0x2000).unwrap();
        let trimmed = garbage_collect(&[obj], "_start");
        let twice = link_at_base_gc(&trimmed, "_start", 0x2000).unwrap();
        assert_eq!(twice.text, once.text, "a second trim must copy nothing the first did not");
        assert_eq!(debug_word(&twice, ".debug_info", 0), 0x2000);
    }

    #[test]
    fn gc_sections_remaps_a_debug_reference_to_code_that_moved() {
        let mut objects = [debug_obj(
            Machine::RiscV,
            &[0u8; 12],
            &[("_start", 0, 4), ("dead", 4, 4), ("keep", 8, 4)],
            &[(
                ".debug_info",
                &[0u8; 8],
                &[(0, DTarget::Code("_start")), (4, DTarget::Code("keep"))],
            )],
        )];
        let keep = objects[0]
            .symbols
            .iter()
            .position(|s| s.name == "keep")
            .expect("the fixture defines `keep`") as u32;
        objects[0].relocations.push(ParsedRelocation {
            offset: 0,
            symbol: keep,
            kind: riscv::R_RISCV_32,
            addend: 0,
            implicit_addend: false,
        });
        let image = link_at_base_gc(&objects, "_start", 0x2000).unwrap();
        assert_eq!(debug_word(&image, ".debug_info", 0), 0x2000, "entry first");
        assert_eq!(debug_word(&image, ".debug_info", 4), 0x2004);
    }

    /// An object laid out as a compiled archive member lays one: `main` in `.text`, two constants
    /// it addresses through their nameless section symbols -- `.rodata.first`, aligned to 8, whose
    /// first word holds `helper`'s address, and `.rodata.second`, aligned to 16 -- and two things
    /// nothing reaches, `dead_native` in `.text.dead` and `unused_float_table` in `.rodata.float`.
    /// Each of `main`'s two words addresses byte 4 of its constant: in the word itself with
    /// `implicit`, as an ARM toolchain's `SHT_REL` lays it, and otherwise in the addend.
    fn native_member(machine: Machine, implicit: bool) -> Object {
        let (absolute, thumb) = match machine {
            Machine::Arm => (arm::R_ARM_ABS32, 1),
            Machine::RiscV => (riscv::R_RISCV_32, 0),
        };
        let section_symbol = |section| Symbol {
            name: "",
            value: 0,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::Section,
            section: SymbolSection::InSection(section),
        };
        let mut dead = func("dead_native", thumb, 4);
        dead.section = SymbolSection::InSection(2);
        let mut table = data("unused_float_table", 0, 16);
        table.section = SymbolSection::InSection(3);
        let symbols = [
            func("main", thumb, 8),
            section_symbol(0),
            section_symbol(1),
            undef("helper"),
            dead,
            table,
        ];
        let (word, addend) = match implicit {
            true => (4u32.to_le_bytes(), 0),
            false => ([0; 4], 4),
        };
        let helper_word = [Relocation {
            offset: 0,
            symbol: 3,
            kind: absolute,
            addend: 0,
        }];
        let sections = [
            Section {
                name: ".rodata.first",
                flags: 2,
                addralign: 8,
                data: &[0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44],
                relocations: &helper_word,
            },
            Section {
                name: ".rodata.second",
                flags: 2,
                addralign: 16,
                data: &[0, 0, 0, 0, 0x55, 0x66, 0x77, 0x88],
                relocations: &[],
            },
            Section {
                name: ".text.dead",
                flags: 6,
                addralign: 4,
                data: &[0; 4],
                relocations: &[],
            },
            Section {
                name: ".rodata.float",
                flags: 2,
                addralign: 4,
                data: &[0; 16],
                relocations: &[],
            },
        ];
        let words = [
            Relocation {
                offset: 0,
                symbol: 1,
                kind: absolute,
                addend,
            },
            Relocation {
                offset: 4,
                symbol: 2,
                kind: absolute,
                addend,
            },
        ];
        let code = [word, word].concat();
        let mut member = read_object(&write_relocatable_object_with_sections(
            machine, &code, &symbols, &words, &sections,
        ))
        .unwrap();
        for r in &mut member.relocations {
            r.implicit_addend = implicit;
        }
        member
    }

    /// `helper`, alone in an object of its own.
    fn helper_for(machine: Machine) -> Object {
        match machine {
            Machine::Arm => obj_arm(&[0x70, 0x47], &[func("helper", 1, 2)], &[]),
            Machine::RiscV => obj(&[0x67, 0x80, 0, 0], &[func("helper", 0, 4)], &[]),
        }
    }

    /// The 32-bit little-endian word at `offset` within `image`'s text.
    fn image_word(image: &LinkedImage, offset: u32) -> u32 {
        let at = offset as usize;
        u32::from_le_bytes(image.text[at..at + 4].try_into().unwrap())
    }

    /// Where `name` lies within `image`'s text.
    fn image_offset(image: &LinkedImage, name: &str) -> u32 {
        image
            .symbols
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the image defines `{name}`"))
            .1
    }

    /// The word `main` holds at `word`, linked at `base`, as an offset within the image's text.
    fn main_word_target(image: &LinkedImage, word: u32, base: u32) -> u32 {
        image_word(image, image_offset(image, "main") + word) - base
    }

    /// The names of the input sections `object` still records.
    fn section_names(object: &Object) -> Vec<&str> {
        object
            .input_sections
            .iter()
            .map(|s| s.name.as_str())
            .collect()
    }

    /// A CONSTANT ADDRESSED THROUGH ITS SECTION KEEPS THAT SECTION, AND NOTHING ELSE OF ITS OBJECT.
    #[test]
    fn a_constant_addressed_through_its_section_keeps_that_section_and_not_its_object() {
        let member = native_member(Machine::Arm, false);
        assert!(
            !resolves_against_its_own_layout(&member),
            "the member records its sections"
        );
        let trimmed = garbage_collect(&[member, helper_for(Machine::Arm)], "main");
        assert_eq!(
            section_names(&trimmed[0]),
            [".text", ".rodata.first", ".rodata.second"],
            "the two constants `main` addresses are kept, `.text.dead` and `.rodata.float` are not"
        );
        assert!(
            !defines(&trimmed[0], "dead_native"),
            "a function nothing calls drops"
        );
    }

    /// AN OFFSET INTO A KEPT SECTION STILL LANDS ON ITS BYTE, WHETHER IT RIDES IN THE INSTRUCTION
    /// (ARM's implicit addend) OR IN THE RELOCATION (ARM's and RISC-V's explicit one).
    #[test]
    fn an_offset_into_a_kept_section_lands_on_the_same_byte_implicit_or_explicit() {
        for (machine, implicit) in [
            (Machine::Arm, true),
            (Machine::Arm, false),
            (Machine::RiscV, false),
        ] {
            let trimmed = garbage_collect(
                &[native_member(machine, implicit), helper_for(machine)],
                "main",
            );
            let image = link_with_archives(&trimmed, &[], "main", Some(0x1000)).unwrap();
            let target = main_word_target(&image, 0, 0x1000);
            assert_eq!(
                image_word(&image, target),
                0x4433_2211,
                "{machine:?}, implicit {implicit}: the word addresses byte 4 of `.rodata.first`"
            );
        }
    }

    /// TWO NAMELESS SECTION SYMBOLS ARE TWO TARGETS. They share the empty name, so a trim that
    /// re-found a target by name would point both words at one constant.
    #[test]
    fn two_anonymous_constants_stay_distinct() {
        let trimmed = garbage_collect(
            &[native_member(Machine::Arm, false), helper_for(Machine::Arm)],
            "main",
        );
        let image = link_with_archives(&trimmed, &[], "main", Some(0x1000)).unwrap();
        assert_eq!(
            image_word(&image, main_word_target(&image, 0, 0x1000)),
            0x4433_2211
        );
        assert_eq!(
            image_word(&image, main_word_target(&image, 4, 0x1000)),
            0x8877_6655
        );
    }

    /// A KEPT SECTION KEEPS ITS ALIGNMENT, in the trimmed object and in the image.
    #[test]
    fn a_kept_section_keeps_its_alignment() {
        let trimmed = garbage_collect(
            &[native_member(Machine::Arm, false), helper_for(Machine::Arm)],
            "main",
        );
        for (name, align) in [(".rodata.first", 8), (".rodata.second", 16)] {
            let section = trimmed[0]
                .input_sections
                .iter()
                .find(|s| s.name == name)
                .unwrap();
            assert_eq!(section.offset % align, 0, "{name} in the trimmed object");
        }
        let image = link_with_archives(&trimmed, &[], "main", Some(0x1000)).unwrap();
        assert_eq!(
            (main_word_target(&image, 0, 0x1000) - 4) % 8,
            0,
            "`.rodata.first` in the image"
        );
        assert_eq!(
            (main_word_target(&image, 4, 0x1000) - 4) % 16,
            0,
            "`.rodata.second` in the image"
        );
    }

    /// A KEPT SECTION'S OWN REFERENCES ARE FOLLOWED: `helper` is named only by a word inside
    /// `.rodata.first`, and survives, and the word holds its address.
    #[test]
    fn a_section_kept_whole_keeps_what_it_refers_to() {
        let trimmed = garbage_collect(
            &[native_member(Machine::Arm, false), helper_for(Machine::Arm)],
            "main",
        );
        assert!(
            defines(&trimmed[1], "helper"),
            "the constant's reference keeps `helper`"
        );
        let image = link_with_archives(&trimmed, &[], "main", Some(0x1000)).unwrap();
        let first = main_word_target(&image, 0, 0x1000) - 4;
        assert_eq!(
            image_word(&image, first),
            0x1000 + image_offset(&image, "helper") + 1,
            "the constant holds `helper`'s Thumb address"
        );
    }

    /// AN UNREFERENCED NATIVE CONSTANT DROPS. A managed object's data, which the backend lays in
    /// its executable text, is still kept regardless, as before.
    #[test]
    fn an_unreferenced_native_constant_drops_and_managed_data_stays() {
        let managed = obj_arm(
            &[0x70, 0x47, 0, 0, 1, 2, 3, 4],
            &[func("other", 1, 2), data("managed_blob", 4, 4)],
            &[],
        );
        let trimmed = garbage_collect(
            &[
                native_member(Machine::Arm, false),
                helper_for(Machine::Arm),
                managed,
            ],
            "main",
        );
        assert!(
            !defines(&trimmed[0], "unused_float_table"),
            "native read-only data is kept by reference"
        );
        assert!(
            defines(&trimmed[2], "managed_blob"),
            "data in executable text is kept regardless"
        );
    }

    /// A SECOND TRIM KEEPS WHAT THE FIRST KEPT. The product link trims twice, so the first trim's
    /// output has to record its sections as the reader did.
    #[test]
    fn a_second_trim_keeps_what_the_first_kept() {
        let once = garbage_collect(
            &[native_member(Machine::Arm, true), helper_for(Machine::Arm)],
            "main",
        );
        let twice = garbage_collect(&once, "main");
        assert_eq!(twice[0].text, once[0].text, "the same bytes");
        assert_eq!(
            twice[0].input_sections, once[0].input_sections,
            "the same sections"
        );
        let image = link_with_archives(&twice, &[], "main", Some(0x1000)).unwrap();
        assert_eq!(
            image_word(&image, main_word_target(&image, 0, 0x1000)),
            0x4433_2211
        );
    }

    /// A REFERENCE FROM CODE NOTHING KEEPS KEEPS NO SECTION.
    #[test]
    fn a_section_referenced_only_from_dropped_code_drops() {
        let mut member = native_member(Machine::Arm, false);
        member
            .symbols
            .iter_mut()
            .find(|s| s.name == "main")
            .unwrap()
            .size = 4;
        let trimmed = garbage_collect(&[member, helper_for(Machine::Arm)], "main");
        assert_eq!(section_names(&trimmed[0]), [".text", ".rodata.first"]);
    }

    /// AN EMPTY SECTION A RELOCATION ADDRESSES KEEPS AN ADDRESS, THROUGH BOTH TRIMS.
    #[test]
    fn an_empty_section_keeps_its_address_through_both_trims() {
        let empty = Symbol {
            name: "",
            value: 0,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::Section,
            section: SymbolSection::InSection(0),
        };
        let member = read_object(&write_relocatable_object_with_sections(
            Machine::Arm,
            &[0; 4],
            &[func("main", 1, 4), empty],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
            &[Section {
                name: ".rodata.empty",
                flags: 2,
                addralign: 4,
                data: &[],
                relocations: &[],
            }],
        ))
        .unwrap();
        let once = garbage_collect(&[member], "main");
        let twice = garbage_collect(&once, "main");
        for objects in [&once, &twice] {
            let section = objects[0]
                .input_sections
                .iter()
                .find(|s| s.name == ".rodata.empty")
                .unwrap();
            let image = link_with_archives(objects, &[], "main", Some(0x1000)).unwrap();
            assert_eq!(image_word(&image, 0), 0x1000 + section.offset);
        }
    }

    /// A `.bss` SYMBOL OWNS NO TEXT RELOCATION. Its value is an offset into the RAM extent, so the
    /// text relocations that happen to lie at the same number belong to someone else.
    #[test]
    fn a_bss_symbol_does_not_keep_the_text_relocations_at_its_offset() {
        let mut member = obj_arm(
            &[0; 12],
            &[
                func("main", 1, 4),
                func("unused_caller", 5, 4),
                func("unused_callee", 9, 4),
                data("zero_state", 0, 8),
            ],
            &[
                Relocation {
                    offset: 0,
                    symbol: 3,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                },
                Relocation {
                    offset: 4,
                    symbol: 2,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                },
            ],
        );
        let state = member
            .symbols
            .iter()
            .position(|s| s.name == "zero_state")
            .unwrap();
        member.symbols[state].bss = true;
        member.input_sections[0]
            .symbols
            .retain(|&i| i as usize != state);
        member.bss_len = 8;
        member.bss_align = 4;
        let trimmed = garbage_collect(&[member], "main");
        assert!(defines(&trimmed[0], "zero_state"), "the extent survives");
        assert!(!defines(&trimmed[0], "unused_caller"));
        assert!(
            !defines(&trimmed[0], "unused_callee"),
            "nothing kept calls it"
        );
    }

    /// A MAPPING SYMBOL IN A KEPT SECTION IS NOT A NAME THE LINK KEEPS. Every ARM object marks its
    /// code and data with `$t` and `$d`; were the mark of one kept section a kept name, every section
    /// of every object that carries the same mark would follow it.
    #[test]
    fn a_mapping_symbol_in_a_kept_section_is_not_a_name_the_link_keeps() {
        let mapping = |section| Symbol {
            name: "$d",
            value: 0,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::NoType,
            section: SymbolSection::InSection(section),
        };
        let mut marked = native_member(Machine::Arm, false);
        let first = marked
            .input_sections
            .iter()
            .position(|s| s.name == ".rodata.first")
            .unwrap();
        let index = marked.symbols.len() as u32;
        marked.symbols.push(lamella_elf::ParsedSymbol {
            name: String::from("$d"),
            value: marked.input_sections[first].offset,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::NoType,
            defined: true,
            section: None,
            bss: false,
            data: false,
        });
        marked.input_sections[first].symbols.push(index);
        let helper = read_object(&write_relocatable_object_with_sections(
            Machine::Arm,
            &[0x70, 0x47],
            &[func("helper", 1, 2), mapping(0)],
            &[],
            &[Section {
                name: ".rodata.unused",
                flags: 2,
                addralign: 4,
                data: &[0; 8],
                relocations: &[],
            }],
        ))
        .unwrap();
        let objects = [marked, helper];
        assert!(!kept_names(&objects, "main").contains("$d"));
        let trimmed = garbage_collect(&objects, "main");
        assert!(section_names(&trimmed[0]).contains(&".rodata.first"));
        assert_eq!(
            section_names(&trimmed[1]),
            [".text"],
            "the other object's `$d` section is not kept for the first one's"
        );
    }

    /// A LOCAL LABEL A RELOCATION NAMES KEEPS ITS OWN SECTION AND NO OTHER: a local of the same name
    /// in another object is a different label.
    #[test]
    fn a_local_label_a_relocation_names_keeps_only_its_own_section() {
        let pool = |section| Symbol {
            name: "pool",
            value: 0,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::NoType,
            section: SymbolSection::InSection(section),
        };
        let rodata = |name| Section {
            name,
            flags: 2,
            addralign: 4,
            data: &[7, 0, 0, 0],
            relocations: &[],
        };
        let addressing = read_object(&write_relocatable_object_with_sections(
            Machine::Arm,
            &[0; 4],
            &[func("main", 1, 4), pool(0)],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
            &[rodata(".rodata.pool")],
        ))
        .unwrap();
        let other = read_object(&write_relocatable_object_with_sections(
            Machine::Arm,
            &[0x70, 0x47],
            &[func("unused", 1, 2), pool(0)],
            &[],
            &[rodata(".rodata.other")],
        ))
        .unwrap();
        let trimmed = garbage_collect(&[addressing, other], "main");
        assert_eq!(section_names(&trimmed[0]), [".text", ".rodata.pool"]);
        assert!(
            section_names(&trimmed[1]).is_empty(),
            "nothing of the other object is kept, its `pool` included"
        );
    }

    /// A DATA SYMBOL AT AN ODD OFFSET IS COPIED FROM ITS OWN FIRST BYTE. Only an ARM function's
    /// value carries the Thumb bit; clearing bit 0 of every value copied an odd data symbol from the
    /// byte before it, and lost its last byte.
    #[test]
    fn a_data_symbol_at_an_odd_offset_is_copied_from_its_own_first_byte() {
        let member = obj_arm(
            &[0, 0, 0, 0, 0xA4, 0xA5, 0xA6, 0xA7],
            &[func("main", 1, 4), data("odd", 5, 3)],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_ABS32,
                addend: 0,
            }],
        );
        let trimmed = garbage_collect(&[member], "main");
        let image = link_with_archives(&trimmed, &[], "main", Some(0x1000)).unwrap();
        let odd = image_offset(&image, "odd") as usize;
        assert_eq!(image.text[odd..odd + 3], [0xA5, 0xA6, 0xA7]);
    }

    /// AN OBJECT WITHOUT SECTION RECORDS IS KEPT WHOLE, AS BEFORE: one built in memory cannot say
    /// where a nameless target's section begins and ends.
    #[test]
    fn an_object_without_section_records_is_kept_whole() {
        let mut member = native_member(Machine::Arm, false);
        member.input_sections.clear();
        assert!(resolves_against_its_own_layout(&member));
        let trimmed = garbage_collect(core::slice::from_ref(&member), "main");
        assert_eq!(trimmed[0].text, member.text);
        assert!(defines(&trimmed[0], "dead_native"));
    }

    /// IDENTICAL CODE REACHING DIFFERENT NAMELESS CONSTANTS NEVER FOLDS. Both targets have the
    /// empty name, so a fingerprint by name would call `a` and `b` interchangeable.
    #[test]
    fn identical_code_reaching_different_anonymous_constants_never_folds() {
        let section_symbol = |section| Symbol {
            name: "",
            value: 0,
            size: 0,
            binding: Binding::Local,
            kind: SymbolType::Section,
            section: SymbolSection::InSection(section),
        };
        let constants = read_object(&write_relocatable_object_with_sections(
            Machine::Arm,
            &[0; 8],
            &[
                func("a", 1, 4),
                func("b", 5, 4),
                section_symbol(0),
                section_symbol(1),
            ],
            &[
                Relocation {
                    offset: 0,
                    symbol: 2,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                },
                Relocation {
                    offset: 4,
                    symbol: 3,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                },
            ],
            &[
                Section {
                    name: ".rodata.a",
                    flags: 2,
                    addralign: 4,
                    data: &[1, 0, 0, 0],
                    relocations: &[],
                },
                Section {
                    name: ".rodata.b",
                    flags: 2,
                    addralign: 4,
                    data: &[2, 0, 0, 0],
                    relocations: &[],
                },
            ],
        ))
        .unwrap();
        let main = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x00, 0xF0, 0x00, 0xD0],
            &[func("main", 1, 8), undef("a"), undef("b")],
            &[
                Relocation {
                    offset: 0,
                    symbol: 1,
                    kind: arm::R_ARM_THM_CALL,
                    addend: -4,
                },
                Relocation {
                    offset: 4,
                    symbol: 2,
                    kind: arm::R_ARM_THM_CALL,
                    addend: -4,
                },
            ],
        );
        let image = link_icf_with_archives(&[main, constants], &[], "main", Some(0x1000)).unwrap();
        let (a, b) = (image_offset(&image, "a"), image_offset(&image, "b"));
        assert_ne!(a, b, "`a` and `b` keep their own bodies");
        assert_eq!(image_word(&image, image_word(&image, a) - 0x1000), 1);
        assert_eq!(image_word(&image, image_word(&image, b) - 0x1000), 2);
    }

    /// Where `lamella-aot` links an RP2350 image: its text at `0x1000_0100`, its RAM window from
    /// `0x2001_0000`.
    const FLASH_TEXT: u32 = 0x1000_0100;
    const RAM_WINDOW: (u32, u32) = (0x2001_0000, 0x6_0000);
    /// `sh_flags` of a function placed in RAM by its section's name: allocatable and executable.
    const RAM_CODE: u32 = 0x6;
    /// `sh_flags` of writable data: allocatable and writable.
    const RAM_DATA: u32 = 0x3;

    fn symbol_in(img: &LinkedImage, name: &str) -> u32 {
        img.symbols
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the link defines no {name}"))
            .1
    }

    fn word_in(bytes: &[u8], at: u32) -> u32 {
        let at = at as usize;
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    /// `f0` in flash calling `in_ram`, a function placed in `.data.in_ram` and local to its object:
    /// the shape of the PSRAM bring-up, whose flash code calls its RAM nucleus with a plain `bl`.
    fn flash_calls_ram() -> Object {
        read_object(&write_relocatable_object_with_sections(
            Machine::Arm,
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
            &[
                func("f0", 1, 6),
                Symbol {
                    name: "in_ram",
                    value: 1,
                    size: 4,
                    binding: Binding::Local,
                    kind: SymbolType::Func,
                    section: SymbolSection::InSection(0),
                },
            ],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
            &[Section {
                name: ".data.in_ram",
                flags: RAM_CODE,
                addralign: 2,
                data: &[0x02, 0x20, 0x70, 0x47],
                relocations: &[],
            }],
        ))
        .unwrap()
    }

    #[test]
    fn a_function_in_the_data_run_is_called_from_flash_through_a_veneer_into_ram() {
        let img = link_gc_with_archives_ram_and_data(
            &[flash_calls_ram()],
            &[],
            "f0",
            &[],
            Some(FLASH_TEXT),
            RAM_WINDOW,
        )
        .unwrap();
        assert_eq!(
            symbol_in(&img, DATA_START_SYMBOL),
            RAM_WINDOW.0 - FLASH_TEXT
        );
        assert_eq!(
            symbol_in(&img, DATA_END_SYMBOL),
            RAM_WINDOW.0 + 4 - FLASH_TEXT
        );
        assert_eq!(&img.text[0..4], &[0x00, 0xF0, 0x02, 0xF8]);
        assert_eq!(
            &img.text[8..20],
            &[
                0x01, 0xB4, 0x02, 0x48, 0x84, 0x46, 0x01, 0xBC, 0x60, 0x47, 0x00, 0xBF
            ]
        );
        assert_eq!(word_in(&img.text, 20), RAM_WINDOW.0 | 1);
        assert_eq!(symbol_in(&img, DATA_LOAD_SYMBOL), 24);
        assert_eq!(&img.text[24..], &[0x02, 0x20, 0x70, 0x47]);
    }

    #[test]
    fn the_data_run_s_relocations_resolve_where_the_run_executes() {
        let object = read_object(&write_relocatable_object_with_sections(
            Machine::Arm,
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
            &[
                func("f0", 1, 6),
                Symbol {
                    name: "a",
                    value: 1,
                    size: 6,
                    binding: Binding::Local,
                    kind: SymbolType::Func,
                    section: SymbolSection::InSection(0),
                },
                Symbol {
                    name: "b",
                    value: 1,
                    size: 4,
                    binding: Binding::Local,
                    kind: SymbolType::Func,
                    section: SymbolSection::InSection(1),
                },
                Symbol {
                    name: "ptr",
                    value: 0,
                    size: 4,
                    binding: Binding::Global,
                    kind: SymbolType::NoType,
                    section: SymbolSection::InSection(2),
                },
            ],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
            &[
                Section {
                    name: ".data.a",
                    flags: RAM_CODE,
                    addralign: 2,
                    data: &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47],
                    relocations: &[Relocation {
                        offset: 0,
                        symbol: 2,
                        kind: arm::R_ARM_THM_CALL,
                        addend: -4,
                    }],
                },
                Section {
                    name: ".data.b",
                    flags: RAM_CODE,
                    addralign: 2,
                    data: &[0x03, 0x20, 0x70, 0x47],
                    relocations: &[],
                },
                Section {
                    name: ".data.ptr",
                    flags: RAM_DATA,
                    addralign: 4,
                    data: &[0; 4],
                    relocations: &[Relocation {
                        offset: 0,
                        symbol: 0,
                        kind: arm::R_ARM_ABS32,
                        addend: 0,
                    }],
                },
            ],
        ))
        .unwrap();
        let img = link_gc_with_archives_ram_and_data(
            &[object],
            &[],
            "f0",
            &[],
            Some(FLASH_TEXT),
            RAM_WINDOW,
        )
        .unwrap();
        let load = symbol_in(&img, DATA_LOAD_SYMBOL);
        let start = i64::from(symbol_in(&img, DATA_START_SYMBOL) + FLASH_TEXT);
        assert_eq!(start + 4 + extract_thm_call(&img.text, load), start + 6);
        assert_eq!(word_in(&img.text, load + 12), FLASH_TEXT | 1);
    }

    #[test]
    fn a_link_whose_startup_copies_no_data_refuses_an_object_that_carries_some() {
        let refusal = LinkError::InitializedDataNotCopied(String::from(".data.in_ram"));
        let object = flash_calls_ram();
        assert_eq!(
            link_gc_with_archives_ram(
                core::slice::from_ref(&object),
                &[],
                "f0",
                &[],
                Some(FLASH_TEXT),
                RAM_WINDOW
            )
            .unwrap_err(),
            refusal
        );
        assert_eq!(
            link_at_base(core::slice::from_ref(&object), "f0", FLASH_TEXT).unwrap_err(),
            refusal
        );
        assert_eq!(link_gc(&[object], "f0").unwrap_err(), refusal);
    }

    #[test]
    fn a_link_without_data_comes_out_the_same_on_both_paths_and_names_no_data_run() {
        let object = obj_arm(
            &[0x00, 0xF0, 0x00, 0xD0, 0x70, 0x47, 0x70, 0x47],
            &[func("f0", 1, 6), func("g", 7, 2)],
            &[Relocation {
                offset: 0,
                symbol: 1,
                kind: arm::R_ARM_THM_CALL,
                addend: -4,
            }],
        );
        let plain = link_gc_with_archives_ram(
            core::slice::from_ref(&object),
            &[],
            "f0",
            &[],
            Some(FLASH_TEXT),
            RAM_WINDOW,
        )
        .unwrap();
        let copying = link_gc_with_archives_ram_and_data(
            &[object],
            &[],
            "f0",
            &[],
            Some(FLASH_TEXT),
            RAM_WINDOW,
        )
        .unwrap();
        assert_eq!(plain.text, copying.text);
        assert_eq!(plain.entry_offset, copying.entry_offset);
        assert_eq!(plain.symbols, copying.symbols);
        for name in [DATA_LOAD_SYMBOL, DATA_START_SYMBOL, DATA_END_SYMBOL] {
            assert!(copying.symbols.iter().all(|(n, _)| n != name), "{name}");
        }
    }

    #[test]
    fn the_data_run_lies_above_the_statics_and_the_bss_run_outside_their_brackets() {
        let link = |data: &[Section]| {
            let mut object = read_object(&write_relocatable_object_with_sections(
                Machine::Arm,
                &[0x70, 0x47, 0x00, 0xBF, 0, 0, 0, 0],
                &[func("f0", 1, 8), undef(STATICS_END_SYMBOL)],
                &[Relocation {
                    offset: 4,
                    symbol: 1,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                }],
                data,
            ))
            .unwrap();
            object.bss_len = 6;
            object.bss_align = 2;
            link_gc_with_archives_ram_and_data(
                &[object],
                &[],
                "f0",
                &[],
                Some(FLASH_TEXT),
                RAM_WINDOW,
            )
            .unwrap()
        };
        let without = link(&[]);
        let with = link(&[Section {
            name: ".data.k",
            flags: RAM_DATA,
            addralign: 8,
            data: &[7; 8],
            relocations: &[],
        }]);
        let statics_end = symbol_in(&without, STATICS_END_SYMBOL);
        assert_eq!(symbol_in(&with, STATICS_END_SYMBOL), statics_end);
        assert_eq!(statics_end + FLASH_TEXT, RAM_WINDOW.0 + 4 + 6);
        let start = symbol_in(&with, DATA_START_SYMBOL) + FLASH_TEXT;
        assert_eq!(start, (statics_end + FLASH_TEXT).next_multiple_of(8));
        assert_eq!(symbol_in(&with, DATA_END_SYMBOL) + FLASH_TEXT, start + 8);
        assert_eq!(
            &with.text[symbol_in(&with, DATA_LOAD_SYMBOL) as usize..],
            &[7; 8]
        );
    }

    #[test]
    fn a_data_run_past_the_window_is_refused() {
        assert_eq!(
            link_gc_with_archives_ram_and_data(
                &[flash_calls_ram()],
                &[],
                "f0",
                &[],
                Some(FLASH_TEXT),
                (RAM_WINDOW.0, 2),
            )
            .unwrap_err(),
            LinkError::StaticsOverflow { needed: 4, cap: 2 }
        );
    }

    #[test]
    fn the_dead_strip_keeps_a_function_only_the_data_run_names() {
        let object = read_object(&write_relocatable_object_with_sections(
            Machine::Arm,
            &[0x70, 0x47, 0x70, 0x47],
            &[
                func("f0", 1, 2),
                func("g", 3, 2),
                Symbol {
                    name: "hook",
                    value: 0,
                    size: 4,
                    binding: Binding::Global,
                    kind: SymbolType::NoType,
                    section: SymbolSection::InSection(0),
                },
            ],
            &[],
            &[Section {
                name: ".data.hook",
                flags: RAM_DATA,
                addralign: 4,
                data: &[0; 4],
                relocations: &[Relocation {
                    offset: 0,
                    symbol: 1,
                    kind: arm::R_ARM_ABS32,
                    addend: 0,
                }],
            }],
        ))
        .unwrap();
        let img = link_gc_with_archives_ram_and_data(
            &[object],
            &[],
            "f0",
            &[],
            Some(FLASH_TEXT),
            RAM_WINDOW,
        )
        .unwrap();
        let load = symbol_in(&img, DATA_LOAD_SYMBOL);
        assert_eq!(
            word_in(&img.text, load),
            (FLASH_TEXT + symbol_in(&img, "g")) | 1
        );
    }
}
