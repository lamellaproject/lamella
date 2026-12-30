//! The on-device GC heap: the same mark-compact engine as [`crate::heap::Heap`], but
//! over a fixed raw memory region with the on-device object/type representation the AOT
//! backend (`lamella_aot::arm32`) emits. Where the host-test [`crate::heap::Heap`] backs
//! its bytes with a `Vec<u8>` and names a type by a *table index* in the object header,
//! this heap backs its bytes with a caller-provided `(*mut u8, len)` region (the linker's
//! `.heap` section) and names a type by the *`*const TypeDesc` pointer* in the header --
//! exactly the two device swaps the module headers flagged. The mark-compact *algorithm*
//! is reused verbatim ([`crate::heap::mark_compact`]); only the header-word -> type lookup
//! differs, supplied here by [`PtrResolver`] (dereference the pointer) versus the host's
//! table-index lookup. One collector, two resolvers.

#[cfg(test)]
extern crate alloc;

use core::slice;

use crate::heap::{align_up, Ref, ALIGN, HEADER_SIZE};
#[cfg(feature = "gc-collect")]
use crate::finalization::{Finalization, Finalizers};
#[cfg(feature = "gc-collect")]
use crate::heap::TypeResolver;
#[cfg(all(feature = "gc-collect", feature = "host-heap"))]
use crate::heap::{mark_compact, StackMapTable};

/// A type's on-device GC layout, in the exact memory shape the AOT backend emits and the
/// object header points at:
/// `[u32 payload_size][u32 nrefs][u32 type_tag][u32 base_ptr][u32 ref_offsets...]`, word-aligned. `#[repr(C)]` with the count immediately followed by the inline offsets,
/// so the collector reads it straight from the descriptor address in an object's header.
///
/// This is the device counterpart of [`crate::heap::TypeDesc`] (the host's owned,
/// `Vec`-backed form); the two describe the same thing, but this one *is* the wire bytes
/// rather than a decoded copy, because on device the header holds the descriptor's address.
#[repr(C)]
pub struct DeviceTypeDesc {
    /// The payload size in bytes (excluding the header). The allocator rounds the
    /// reserved space up to [`ALIGN`].
    pub payload_size: u32,
    /// The number of reference fields, i.e. the length of the `ref_offsets` array.
    pub nrefs: u32,
    /// The type's FNV tag, at a FIXED offset so a mixed-mode `type_tag <-> type_id` read is a
    /// constant-offset load rather than `nrefs` arithmetic. Not used by the collector; declared so
    /// this struct is the emitted layout rather than a subset of it.
    pub type_tag: u32,
    /// A `data_word_diff` to the base type's descriptor (0 for `System.Object`), which the
    /// backend's broad-base `castclass` and the mixed-mode base-chain walk follow. Not used by the
    /// collector; declared for the same reason as `type_tag`.
    pub base_ptr: u32,
    /// The first element of the inline `ref_offsets` array; the remaining `nrefs - 1`
    /// `u32`s follow it contiguously. Each is a byte offset within the payload of a
    /// 4-byte slot holding a child reference. A zero-`nrefs` descriptor leaves this word
    /// unread (it is the start of the next descriptor / padding).
    ///
    /// **These two words were absent from this struct** while the emitters wrote them, so the
    /// declared shape and the wire shape disagreed and `REF_OFFSETS_BASE` was computed from the
    /// declared one. Keeping every emitted word here means the next divergence is a compile-time
    /// mismatch rather than a silently shifted read.
    pub ref_offsets: [u32; 1],
}

// The private cell has one pointer-sized payload slot. Only the collector
// may treat it as a reference during relocation. In particular, its strong
// offset count must be zero. Keep the weak offset beside the descriptor.
// Generated interface calls depend on the layout after the strong offsets.
#[cfg(feature = "gc-collect")]
static WEAK_LAYOUTS: [(DeviceTypeDesc, u32); 1] = [(
    DeviceTypeDesc {
        payload_size: 4,
        nrefs: 0,
        type_tag: 0,
        base_ptr: 0,
        ref_offsets: [0],
    },
    0,
)];

impl DeviceTypeDesc {
    /// Descriptor passed to the ordinary allocator by System.WeakReference.
    /// Each cell lives exactly as long as the strong reference to the cell.
    #[cfg(feature = "gc-collect")]
    pub fn weak_cell() -> &'static Self {
        &WEAK_LAYOUTS[0].0
    }

    #[cfg(feature = "gc-collect")]
    fn weak_offsets(desc: *const Self, visit: &mut dyn FnMut(u32)) {
        for (cell, offset) in &WEAK_LAYOUTS {
            if core::ptr::eq(desc, cell) {
                visit(*offset);
            }
        }
    }

    /// The byte offset, within a [`DeviceTypeDesc`], of the inline `ref_offsets` array: past the
    /// FOUR fixed header words `payload_size@0`, `nrefs@4`, `type_tag@8`, `base_ptr@12`.
    ///
    #[cfg_attr(not(feature = "gc-collect"), allow(dead_code))]
    pub(crate) const REF_OFFSETS_BASE: usize = 4 * 4;

    /// Reads the `i`th reference offset out of the descriptor at `desc` (a raw `*const
    /// TypeDesc` from an object header). `i` must be `< nrefs`.
    ///
    /// # Safety
    /// `desc` must point at a valid [`DeviceTypeDesc`] blob (the backend emits one per
    /// type and stores its address in each object's header) and `i < nrefs`, so the read
    /// stays within the descriptor's inline `ref_offsets` array.
    #[cfg_attr(not(feature = "gc-collect"), allow(dead_code))]
    unsafe fn ref_offset(desc: *const DeviceTypeDesc, i: u32) -> u32 {
        unsafe {
            let base = desc.cast::<u8>().add(Self::REF_OFFSETS_BASE).cast::<u32>();
            base.add(i as usize).read_unaligned()
        }
    }

    /// The descriptor's first two words, read under BOTH spellings at once: for a class they are
    /// `payload_size` and `nrefs`; for an array they are `MARK | rank` and `element_kind` (see the
    /// array-descriptor note below). The struct declares the class spelling because that is the
    /// general form; a caller decides which reading applies with [`array_shape`].
    ///
    /// # Safety
    /// `desc` must point at a valid [`DeviceTypeDesc`] blob, as for [`DeviceTypeDesc::ref_offset`].
    #[cfg_attr(not(feature = "gc-collect"), allow(dead_code))]
    unsafe fn header_words(desc: *const DeviceTypeDesc) -> (u32, u32) {
        unsafe { ((*desc).payload_size, (*desc).nrefs) }
    }
}


/// Marks a descriptor as describing an ARRAY rather than a class, in the high bits of word 0; the
/// low bits carry the rank (1 = a single-dimensional array). No real payload size can collide:
/// payload sizes are object byte sizes, far below this.
pub const ARRAY_DESC_MARK: u32 = 0xA500_0000;

/// The mask selecting [`ARRAY_DESC_MARK`] out of word 0; the remainder is the rank.
pub const ARRAY_DESC_MARK_MASK: u32 = 0xFF00_0000;

/// Element kind 0 -- the elements are REFERENCES, one 4-byte slot each, which the collector traces
/// and relocates. Collision-free by construction: the primitive code space starts at 1.
pub const ELEMENT_KIND_REFERENCE: u32 = 0;

/// An unmanaged pointer occupies one native word (ECMA-335 1st ed I.11.1.1.1,
/// Unmanaged Pointers as Type Native Unsigned Int). The collector leaves its
/// bits alone even when it points into the managed heap (ECMA-335 1st ed
/// II.13.4.1, Unmanaged Pointers).
pub const ELEMENT_KIND_POINTER: u32 = 0xFC;

/// Element kind for a value type that is not one of the frozen primitives (a struct element). It
/// deliberately carries NO width, because a struct holding references needs per-element offsets this
/// word cannot express. The device resolver strides and scans such an array through the element
/// type's own descriptor instead, which the array descriptor names in `element_desc@16`, and refuses
/// one whose `element_desc@16` is absent.
pub const ELEMENT_KIND_OPAQUE: u32 = 0xFF;

/// Element kind for a `Nullable<T>` element. To the collector it is a struct element like any
/// other: it carries no width, and the array is strided and scanned through the element type's own
/// descriptor in `element_desc@16`. It has a kind of its own because boxing one gives its value or a
/// null reference, not the element itself (ECMA-335 6th ed III.4.1), so the untyped element readers
/// must tell it apart from an element they may box as it is.
pub const ELEMENT_KIND_NULLABLE: u32 = 0xFD;

/// String storage with a trailing zero code unit beyond the managed length.
pub const ELEMENT_KIND_UTF16_STRING: u32 = 0xFE;

/// Whether an array of `element_kind` holds STRUCT elements, which the collector strides and scans
/// through the element type's descriptor rather than by a width the kind carries: a struct, and a
/// `Nullable<T>`, which is stored as a struct.
#[cfg_attr(not(feature = "gc-collect"), allow(dead_code))]
fn is_struct_element(element_kind: u32) -> bool {
    matches!(element_kind, ELEMENT_KIND_OPAQUE | ELEMENT_KIND_NULLABLE)
}

/// A descriptor's `(rank, element_kind)` when word 0 marks it an ARRAY, else `None` (a class).
#[cfg_attr(not(feature = "gc-collect"), allow(dead_code))]
fn array_shape(word0: u32, word1: u32) -> Option<(u32, u32)> {
    (word0 & ARRAY_DESC_MARK_MASK == ARRAY_DESC_MARK).then(|| (word0 & !ARRAY_DESC_MARK_MASK, word1))
}

/// The byte width of one element of `element_kind`, or `None` for a kind that carries no width:
/// [`ELEMENT_KIND_OPAQUE`] and any code this build does not know.
///
/// The primitive codes are the frozen image code space -- `I1=1 U1=2 I2=3 U2=4 I4=5 I8=6 F4=7
/// F8=8` -- so one code covers every element type it is byte-identical to, and the width follows
/// from the code alone. That is exactly what lets the collector stride an array it cannot name.
#[cfg_attr(not(feature = "gc-collect"), allow(dead_code))]
fn element_width(element_kind: u32) -> Option<u32> {
    Some(match element_kind {
        ELEMENT_KIND_REFERENCE | ELEMENT_KIND_POINTER => 4,
        1 | 2 => 1,
        3 | 4 => 2,
        5 | 7 => 4,
        6 | 8 => 8,
        _ => return None,
    })
}

/// The payload footprint, in bytes, of an object whose descriptor's first two words are `word0` and
/// `word1` and whose first payload word is `payload_head`.
///
/// For a class this is word 0 verbatim. For an array it is the element count times the element
/// width, plus the count word -- the same arithmetic the emitted allocation site does, which is
/// what keeps the allocator and the collector agreeing on every object's footprint.
///
/// # Panics
/// When the array cannot be strided: dimension words missing from `leading`, a value-type element
/// (whose width `element_kind` does not carry; the device resolver sizes one from its element
/// descriptor before it gets here, and only one with no element descriptor arrives), or a footprint
/// past the addressable range. Refusing is deliberate -- a wrong footprint does not corrupt one object,
/// it desynchronizes the walk over every object above it.
#[cfg_attr(not(feature = "gc-collect"), allow(dead_code))]
fn payload_extent(word0: u32, word1: u32, leading: &[u32]) -> u32 {
    let Some((rank, element_kind)) = array_shape(word0, word1) else {
        return word0;
    };
    if element_kind == ELEMENT_KIND_UTF16_STRING {
        assert!(rank == 1, "a string descriptor is a vector");
        return array_extent(1, 2, leading)
            .checked_add(2)
            .expect("string terminator exceeds the addressable range");
    }
    let width = element_width(element_kind)
        .expect("an array of value-type elements whose descriptor names no element type carries no width");
    array_extent(rank, width, leading)
}

/// The payload footprint, in bytes, of a rank-`rank` array whose elements are `width` bytes wide and
/// whose leading payload words are `leading`: the dimension words, then the elements.
///
/// # Panics
/// On the refusals [`payload_extent`] documents: dimensions missing from `leading`, or a footprint
/// past the addressable range.
#[cfg_attr(not(feature = "gc-collect"), allow(dead_code))]
fn array_extent(rank: u32, width: u32, leading: &[u32]) -> u32 {
    let dims = leading
        .get(..rank as usize)
        .expect("a rank-N array must present its N dimensions to be sized");
    let count = dims
        .iter()
        .try_fold(1u32, |acc, &dim| acc.checked_mul(dim))
        .expect("array element count exceeds the addressable range");
    count
        .checked_mul(width)
        .and_then(|bytes| bytes.checked_add(4 * rank))
        .expect("array footprint exceeds the addressable range")
}

/// Invokes `f` with the byte offset of each REFERENCE slot of an array of `element_kind` whose
/// dimensions are `dims`: `[dim0]..[dim(N-1)][e0][e1]...`, so element `i` sits at
/// `4 * rank + 4 * i` and the element count is the product of the dimensions. An array of
/// primitives holds no references and yields nothing.
///
/// # Panics
/// On the same unstrideable arrays [`payload_extent`] refuses, and for the same reason: tracing
/// runs before compaction, so an array the walk cannot step over must be refused at the first
/// question asked about it, not the second.
#[cfg(feature = "gc-collect")]
fn for_each_array_ref_offset(rank: u32, element_kind: u32, dims: &[u32], f: &mut dyn FnMut(u32)) {
    let _ = payload_extent(ARRAY_DESC_MARK | rank, element_kind, dims);
    if element_kind != ELEMENT_KIND_REFERENCE {
        return;
    }
    let count = dims
        .iter()
        .take(rank as usize)
        .try_fold(1u32, |acc, &dim| acc.checked_mul(dim))
        .expect("array element count exceeds the addressable range");
    let elements_base = 4 * rank;
    for i in 0..count {
        f(elements_base + i * 4);
    }
}

/// Invokes `f` with the byte offset of each REFERENCE slot of an array of STRUCT elements: `count`
/// elements `stride` bytes apart after the `rank` dimension words, each holding references at the
/// `nrefs` offsets `ref_at` answers, relative to the element's start.
///
/// # Panics
/// On the refusals of [`array_extent`], applied first so the loop below cannot overflow either.
#[cfg(feature = "gc-collect")]
fn for_each_struct_array_ref_offset(
    rank: u32,
    stride: u32,
    dims: &[u32],
    nrefs: u32,
    ref_at: &dyn Fn(u32) -> u32,
    f: &mut dyn FnMut(u32),
) {
    let _ = array_extent(rank, stride, dims);
    if nrefs == 0 {
        return;
    }
    let count = dims
        .iter()
        .take(rank as usize)
        .try_fold(1u32, |acc, &dim| acc.checked_mul(dim))
        .expect("array element count exceeds the addressable range");
    let elements_base = 4 * rank;
    for i in 0..count {
        let element = elements_base + i * stride;
        for r in 0..nrefs {
            f(element + ref_at(r));
        }
    }
}

/// A STRUCT element's layout, from the array descriptor's `element_desc@16`: the stride and the
/// element type's own descriptor.
///
/// The element descriptor's `payload_size` IS the array's stride -- the resolver sizes a value type's
/// descriptor with the very call the inline array stride uses -- and its `ref_offsets` are each
/// element's reference slots, relative to the element's start. `None` when the word is ABSENT (0),
/// which a consumer must refuse rather than read as an address, and when it names no class-form
/// descriptor with a size.
///
/// # Safety
/// `desc` must be a valid ARRAY descriptor (word 0 marked), which is `ARRAY_DESC_WORDS` long, so its
/// fifth word is `element_desc@16`.
#[cfg(feature = "gc-collect")]
unsafe fn struct_element(desc: *const DeviceTypeDesc) -> Option<(u32, *const DeviceTypeDesc)> {
    let relative = unsafe { desc.cast::<u32>().add(4).read_unaligned() };
    if relative == 0 {
        return None;
    }
    let element = (desc as usize as u32).wrapping_add(relative) as usize as *const DeviceTypeDesc;
    let (stride, nrefs) = unsafe { DeviceTypeDesc::header_words(element) };
    (stride != 0 && array_shape(stride, nrefs).is_none()).then_some((stride, element))
}

/// The device resolver: an object's header word is the *address* of its
/// [`DeviceTypeDesc`], dereferenced to answer the engine's payload-size and
/// reference-offset questions. This is the one piece that differs from the host's
/// [`crate::heap::TableResolver`] (a table-index lookup); the mark-compact algorithm is
/// otherwise identical.
#[cfg(feature = "gc-collect")]
struct PtrResolver;

#[cfg(feature = "gc-collect")]
impl TypeResolver for PtrResolver {
    /// A class depends on no payload word; an array depends on its RANK of them, which is stated in
    /// its own descriptor. Reading the descriptor here rather than guessing is what lets a rank-N
    /// array be sized at all -- see [`payload_extent`].
    fn leading_words(&self, header_word: u32) -> u32 {
        let desc = header_word as *const DeviceTypeDesc;
        let (word0, word1) = unsafe { DeviceTypeDesc::header_words(desc) };
        array_shape(word0, word1).map_or(1, |(rank, _)| rank.max(1))
    }

    fn payload_size(&self, header_word: u32, leading: &[u32]) -> u32 {
        let desc = header_word as *const DeviceTypeDesc;
        let (word0, word1) = unsafe { DeviceTypeDesc::header_words(desc) };
        if let Some((rank, kind)) = array_shape(word0, word1)
            && is_struct_element(kind)
        {
            if let Some((stride, _)) = unsafe { struct_element(desc) } {
                return array_extent(rank, stride, leading);
            }
        }
        payload_extent(word0, word1, leading)
    }

    fn for_each_ref_offset(&self, header_word: u32, leading: &[u32], f: &mut dyn FnMut(u32)) {
        let desc = header_word as *const DeviceTypeDesc;
        let (word0, word1) = unsafe { DeviceTypeDesc::header_words(desc) };
        if let Some((rank, element_kind)) = array_shape(word0, word1) {
            if is_struct_element(element_kind) {
                if let Some((stride, element)) = unsafe { struct_element(desc) } {
                    let (_, nrefs) = unsafe { DeviceTypeDesc::header_words(element) };
                    let ref_at = |r: u32| unsafe { DeviceTypeDesc::ref_offset(element, r) };
                    for_each_struct_array_ref_offset(rank, stride, leading, nrefs, &ref_at, f);
                    return;
                }
            }
            for_each_array_ref_offset(rank, element_kind, leading, f);
            return;
        }
        let nrefs = word1;
        for i in 0..nrefs {
            f(unsafe { DeviceTypeDesc::ref_offset(desc, i) });
        }
    }

    fn for_each_weak_offset(&self, header_word: u32, f: &mut dyn FnMut(u32)) {
        DeviceTypeDesc::weak_offsets(header_word as *const DeviceTypeDesc, f);
    }
}

/// A garbage-collected heap over a fixed raw memory region, with the on-device object and
/// type representation. Bump-allocates `[header][payload]` blocks and mark-compacts on
/// out-of-memory, reusing the host engine ([`mark_compact`]) through [`PtrResolver`].
///
/// A reference is an ABSOLUTE ADDRESS -- `base + offset` -- because that is what the mutator holds:
/// `lamella_gc_alloc` hands the emitted code a payload pointer, and that code stores it verbatim and
/// dereferences it directly. [`Self::payload_ptr`] turns an address back into a pointer into the
/// STORAGE, and it is the only line that knows the two can differ.
///
/// # The address space is not the storage
///
/// On device they coincide: `base` is the region's real address, so `base + offset` IS where the
/// bytes are. On a 64-bit host they cannot -- a region address does not fit a `u32`, and a `Ref` is
/// 32 bits by the backend's ABI and may not widen. So the host reasons in a SYNTHETIC device-shaped
/// space ([`Self::HOST_BASE`]) over `Vec` storage: the engine's arithmetic is byte-for-byte the one
/// the device runs, nothing truncates and nothing wraps, and only `payload_ptr` differs.
///
pub struct DeviceHeap {
    /// The raw heap region as a slice. Held as `&'static mut [u8]` because the device
    /// heap lives for the whole program, and it is the STORAGE the addresses below index.
    region: &'static mut [u8],
    /// The base of this heap's ADDRESS SPACE: the region's real address on device, and
    /// [`Self::HOST_BASE`] on a host too wide to hold one. A `Ref` is `base + offset`.
    base: u32,
    /// The bump pointer, an OFFSET from `base`. Survivors compact below it.
    top: u32,
    /// The first FREE BLOCK below `top` that the last collection chained for reuse, as an OFFSET from
    /// `base`; 0 when there is none. Such a block is the gap a pinned survivor kept, and
    /// [`Self::alloc`] takes from the chain before it bumps.
    free: u32,
}

impl DeviceHeap {
    /// Builds a heap over the raw region `[base, base + len)` -- the backend's linker
    /// `.heap` section. The whole region is zeroed (so the reserved null word and every
    /// future payload start zero, matching the host [`crate::heap::Heap::new`] and the
    /// invariant [`Self::alloc`] relies on -- the linker `.heap` may not be BSS); the
    /// first [`ALIGN`] bytes are then reserved so the bump pointer never hands out address
    /// `0` (null), and the rest is the allocatable arena.
    ///
    /// # Safety
    /// `base` must point at `len` bytes of memory that are valid, exclusively owned by
    /// this heap for the program's lifetime (the device heap is never freed), and not
    /// aliased elsewhere. `len` must be at least [`ALIGN`]. On device this region is the
    /// fixed `.heap` section the linker reserves and nothing else touches, so the
    /// `'static` exclusive borrow is sound.
    pub unsafe fn from_raw(base: *mut u8, len: usize) -> DeviceHeap {
        debug_assert!(!base.is_null(), "DeviceHeap::from_raw(null)");
        debug_assert!(len >= ALIGN as usize, "DeviceHeap region smaller than ALIGN");
        let region = unsafe { slice::from_raw_parts_mut(base, len) };
        region.fill(0);
        DeviceHeap {
            base: Self::base_of(base),
            region,
            top: ALIGN,
            free: 0,
        }
    }

    /// A device-shaped base address for a host to reason in, when the real one does not fit a `u32`.
    /// Cortex-M SRAM, so a heap address sits above every flash literal exactly as it does on a board
    /// -- which is the property the collector's range test depends on.
    pub const HOST_BASE: u32 = 0x2000_0000;

    /// This heap's address-space base: the region's real address where that fits a `u32` (every
    /// target the backend emits for), and [`Self::HOST_BASE`] where it does not.
    ///
    fn base_of(region: *mut u8) -> u32 {
        #[cfg(target_pointer_width = "32")]
        {
            region as usize as u32
        }
        #[cfg(not(target_pointer_width = "32"))]
        {
            let _ = region;
            Self::HOST_BASE
        }
    }

    /// The base address of the region as a raw pointer, so an offset (a [`Ref`]) becomes
    /// the real `*mut u8` the backend's emitted code dereferences.
    fn base_ptr(&self) -> *mut u8 {
        self.region.as_ptr() as *mut u8
    }

    /// The base of this heap's address space -- see the type doc. A `Ref` this heap hands out is
    /// `base() + offset`, and `payload_ptr` is what takes one back to the storage.
    #[must_use]
    pub fn base(&self) -> u32 {
        self.base
    }

    /// The bump pointer (the next free address/offset). Equals [`ALIGN`] on an empty
    /// heap; after a collection it is the end of the last survivor.
    #[must_use]
    pub fn top(&self) -> u32 {
        self.top
    }

    /// How many bytes this heap can still hand out: those above the bump pointer, and the FREE
    /// BLOCKS the last collection chained below it. Each counts its header word, as a request's
    /// footprint does, so the figure compares directly with what an allocation needs.
    #[must_use]
    pub fn free_bytes(&self) -> u32 {
        let mut free = self.region.len() as u32 - self.top;
        #[cfg(feature = "gc-collect")]
        {
            let mut block = self.free as usize;
            while block != 0 {
                let Some(&[l0, l1, l2, l3, n0, n1, n2, n3]) = self.region.get(block..block.saturating_add(8)) else {
                    break;
                };
                free += u32::from_le_bytes([l0, l1, l2, l3]) & !crate::heap::FREE_BLOCK;
                block = u32::from_le_bytes([n0, n1, n2, n3]) as usize;
            }
        }
        free
    }

    /// Allocates an object of the type described by `type_desc`: writes the header word (the
    /// descriptor *address*), reserves a zeroed, 4-aligned payload, and returns the *payload* address
    /// as a [`Ref`]. The object goes in the first FREE BLOCK the last collection chained that holds
    /// it, and otherwise at the bump pointer, which it advances. Returns `None` if the object fits in
    /// neither (no collection is attempted here -- the C-ABI entry collects and retries).
    ///
    /// `payload_size` is the footprint the CALLER computed, which is the only source that
    /// exists at this point for a length-dependent object: an array's element count is
    /// written into its payload immediately AFTER this call returns, so the allocator
    /// cannot derive the size from the object the way the collector later does. For a
    /// class the two agree by construction and a debug build asserts it
    /// ([`crate::device::lamella_gc_alloc_impl`]).
    ///
    /// # Safety
    /// `type_desc` must be a valid [`DeviceTypeDesc`] address the backend emitted; its
    /// whole layout is read on every later trace.
    #[must_use]
    pub unsafe fn alloc(
        &mut self,
        payload_size: u32,
        type_desc: *const DeviceTypeDesc,
    ) -> Option<Ref> {
        let reserved = align_up(payload_size);
        let needed = HEADER_SIZE.checked_add(reserved)?;
        #[cfg(feature = "gc-collect")]
        let reused = self.take_free(needed);
        #[cfg(not(feature = "gc-collect"))]
        let reused: Option<u32> = None;
        let object_start = match reused {
            Some(start) => start,
            None => {
                let object_start = self.top;
                let next = object_start.checked_add(needed)?;
                if next as usize > self.region.len() {
                    return None;
                }
                self.top = next;
                object_start
            }
        };
        let header_word = type_desc as u32;
        let at = object_start as usize;
        self.region[at..at + 4].copy_from_slice(&header_word.to_le_bytes());
        Some(Ref(self.base + object_start + HEADER_SIZE))
    }

    /// Takes `needed` bytes from the front of the first FREE BLOCK in the chain that holds them, and
    /// answers where they start. What is left of the block stays a free block, in the chain when it can
    /// still hold a link.
    #[cfg(feature = "gc-collect")]
    fn take_free(&mut self, needed: u32) -> Option<u32> {
        use crate::heap::{FREE_BLOCK, FREE_BLOCK_LINKED};
        let word = |region: &[u8], at: usize| u32::from_le_bytes([region[at], region[at + 1], region[at + 2], region[at + 3]]);
        let mut pointer: Option<usize> = None;
        let mut block = self.free;
        while block != 0 {
            let at = block as usize;
            let length = word(self.region, at) & !FREE_BLOCK;
            let next = word(self.region, at + 4);
            if length >= needed {
                let rest = length - needed;
                let split = at + needed as usize;
                let replacement = if rest >= FREE_BLOCK_LINKED {
                    self.region[split..split + 4].copy_from_slice(&(FREE_BLOCK | rest).to_le_bytes());
                    self.region[split + 4..split + 8].copy_from_slice(&next.to_le_bytes());
                    block + needed
                } else {
                    if rest != 0 {
                        self.region[split..split + 4].copy_from_slice(&(FREE_BLOCK | rest).to_le_bytes());
                    }
                    next
                };
                match pointer {
                    None => self.free = replacement,
                    Some(link) => self.region[link..link + 4].copy_from_slice(&replacement.to_le_bytes()),
                }
                if needed >= FREE_BLOCK_LINKED {
                    self.region[at + 4..at + 8].fill(0);
                }
                return Some(block);
            }
            pointer = Some(at + 4);
            block = next;
        }
        None
    }

    /// Reclaims unreachable objects and compacts survivors, with the roots reported by
    /// `enumerate_roots`. Delegates to the shared [`mark_compact`] engine through
    /// [`PtrResolver`] (the device header-word -> type lookup), so the device collection
    /// is byte-for-byte the same algorithm the host tests exercise.
    #[cfg(all(feature = "gc-collect", feature = "host-heap"))]
    pub fn collect<R>(&mut self, enumerate_roots: R)
    where
        R: FnMut(&mut dyn FnMut(&mut Ref)),
    {
        self.collect_with_pins(enumerate_roots, &[]);
    }

    /// How many `u32` words of mark bitmap [`Self::collect_no_alloc`] needs for this heap.
    ///
    /// Sized from the REGION rather than from the bump pointer, so one buffer allocated once at
    /// startup serves every collection the program will ever run. A caller that sized it from the
    /// current top would get a buffer that fitted until the heap grew.
    #[cfg(feature = "gc-collect")]
    #[must_use]
    pub fn mark_words(&self) -> usize {
        crate::heap::MarkBits::words_for(self.region.len())
    }

    /// How many `u32` words of forwarding index [`Self::collect_no_alloc`] can use for this heap: two
    /// for every 256 bytes of region, about 3% of it, as much as the mark bitmap. Sized from the
    /// region for the reason [`Self::mark_words`] is.
    #[cfg(feature = "gc-collect")]
    #[must_use]
    pub fn index_words(&self) -> usize {
        crate::segments::forwarding_index_words_for(self.region.len())
    }

    /// [`Self::collect_with_pins`] WITHOUT A HEAP ALLOCATOR: the same sliding mark-compact, with its
    /// bookkeeping in `scratch` instead of in a `Vec`, a `BTreeSet` and a `BTreeMap`.
    ///
    /// **This is the entry a device image collects through, and the reason it exists is arithmetic.**
    /// The shared engine's bookkeeping costs roughly 31 bytes per live object and about 2.5x the heap
    /// being compacted, drawn from the Rust global allocator -- which an AOT image does not have, by
    /// design, because `lamella_gc_alloc` IS its allocator and it is the thing that just failed. On a
    /// 3.5 KB device heap that scratch would be about 9 KB, so the image would do better spending the
    /// RAM on the heap and never collecting. See the `collection-scratch-cost` example.
    ///
    /// `scratch` is that bookkeeping's storage, which the caller owns, so on a device it is a band
    /// beside the heap and in a test it is a stack array: the mark bitmap, at least
    /// [`Self::mark_words`] words, and the forwarding index, [`Self::index_words`] words. **Answers
    /// `false` when the bitmap is too small, having collected nothing and moved nothing** -- a bitmap
    /// short of the region would report every address past its end as unreachable, so live objects
    /// would be reclaimed. A collector that cannot prove an object dead must not reclaim it.
    ///
    /// **With the index a collection's time grows with the heap; without one, with its square.** Each
    /// survivor's new place is found by replaying the compaction from the start of the index's chunk
    /// the survivor lies in, rather than from the heap's base. A shorter index, the empty slice
    /// included, collects exactly as a full one does and replays from the base.
    ///
    /// `enumerate_roots` is called TWICE, as it is for [`Self::collect_with_pins`]: once to mark and
    /// once to rewrite. It must report the same slots both times and must not allocate. Each slot is
    /// reported with its [`RootKind`](crate::heap::RootKind): a managed pointer is
    /// [`RootKind::Interior`](crate::heap::RootKind::Interior), and it keeps alive and moves with the
    /// object it points into.
    #[cfg(feature = "gc-collect")]
    pub fn collect_no_alloc<R>(
        &mut self,
        enumerate_roots: R,
        pinned: &[u32],
        scratch: SegmentScratch<'_>,
    ) -> bool
    where
        R: FnMut(&mut dyn FnMut(&mut Ref, crate::heap::RootKind)),
    {
        self.collect_spanning_with(&PtrResolver, None, enumerate_roots, pinned, scratch, ())
    }

    /// Collects as [`Self::collect_no_alloc`] does and keeps objects alive
    /// for their pending finalizers. The runtime must supply the same
    /// registry on every collection of this heap.
    #[cfg(feature = "gc-collect")]
    #[inline(always)]
    pub fn collect_with_registry<R>(
        &mut self,
        enumerate_roots: R,
        pinned: &[u32],
        scratch: SegmentScratch<'_>,
        finalizers: &mut Finalizers<'_>,
    ) -> bool
    where
        R: FnMut(&mut dyn FnMut(&mut Ref, crate::heap::RootKind)),
    {
        self.collect_spanning_with(&PtrResolver, None, enumerate_roots, pinned, scratch, finalizers)
    }

    /// [`Self::collect_no_alloc`] over this heap AND a SECOND SEGMENT: a region at an unrelated address
    /// that the heap spills into once this one is full, such as a PSRAM beside a part's SRAM. One mark
    /// pass covers both, each compacts in place, and no object moves from one to the other.
    ///
    /// `second` is the second segment, which is itself a `DeviceHeap` over its own region, and each
    /// segment works in the [`SegmentScratch`] the embedder hands it. With `second` absent this
    /// collects this heap alone and `second_scratch` is unread. **Answers `false` having moved
    /// nothing** when a bitmap is short of its segment or the two regions overlap.
    ///
    /// `enumerate_roots` is called twice, as for [`Self::collect_no_alloc`], and a root or a pin may
    /// address either segment.
    #[cfg(all(feature = "gc-collect", any(test, feature = "second-segment")))]
    pub fn collect_no_alloc_spanning<R>(
        &mut self,
        second: Option<&mut DeviceHeap>,
        enumerate_roots: R,
        pinned: &[u32],
        scratch: SegmentScratch<'_>,
        second_scratch: SegmentScratch<'_>,
    ) -> bool
    where
        R: FnMut(&mut dyn FnMut(&mut Ref, crate::heap::RootKind)),
    {
        self.collect_spanning_with(
            &PtrResolver,
            second.map(|heap| (heap, second_scratch)),
            enumerate_roots,
            pinned,
            scratch,
            (),
        )
    }

    /// Collects both segments as [`Self::collect_no_alloc_spanning`] does.
    /// The segments share a registry because an object in either segment
    /// can keep an object in the other alive.
    #[cfg(all(feature = "gc-collect", any(test, feature = "second-segment")))]
    #[inline(always)]
    pub fn collect_spanning_registered<R>(
        &mut self,
        second: Option<&mut DeviceHeap>,
        enumerate_roots: R,
        pinned: &[u32],
        scratch: SegmentScratch<'_>,
        second_scratch: SegmentScratch<'_>,
        finalizers: &mut Finalizers<'_>,
    ) -> bool
    where
        R: FnMut(&mut dyn FnMut(&mut Ref, crate::heap::RootKind)),
    {
        self.collect_spanning_with(
            &PtrResolver,
            second.map(|heap| (heap, second_scratch)),
            enumerate_roots,
            pinned,
            scratch,
            finalizers,
        )
    }

    /// The resolver reads type descriptors for both segments. Each segment
    /// supplies its own scratch space, and the collector traces the roots
    /// and pending calls across both regions together.
    #[cfg(feature = "gc-collect")]
    #[inline(always)]
    fn collect_spanning_with<R>(
        &mut self,
        resolver: &dyn TypeResolver,
        second: Option<(&mut DeviceHeap, SegmentScratch<'_>)>,
        enumerate_roots: R,
        pinned: &[u32],
        scratch: SegmentScratch<'_>,
        finalizers: impl Finalization,
    ) -> bool
    where
        R: FnMut(&mut dyn FnMut(&mut Ref, crate::heap::RootKind)),
    {
        use crate::heap::{Compacted, MarkBits};
        use crate::segments::{Segment, mark_compact_segments};
        let mut answers = [Compacted { top: 0, free: 0 }; 2];
        let first = Segment {
            bytes: &mut *self.region,
            base: self.base,
            top: self.top,
            index: scratch.index,
            last_is_empty: false,
        };
        match second {
            None => {
                let mut bits = [MarkBits::new(scratch.marks)];
                let mut segments = [first];
                if !mark_compact_segments(
                    &mut segments,
                    &mut bits,
                    resolver,
                    enumerate_roots,
                    pinned,
                    &mut answers[..1],
                    finalizers,
                ) {
                    return false;
                }
            }
            Some((second, second_scratch)) => {
                let mut bits = [
                    MarkBits::new(scratch.marks),
                    MarkBits::new(second_scratch.marks),
                ];
                let mut segments = [
                    first,
                    Segment {
                        bytes: &mut *second.region,
                        base: second.base,
                        top: second.top,
                        index: second_scratch.index,
                        last_is_empty: false,
                    },
                ];
                if !mark_compact_segments(
                    &mut segments,
                    &mut bits,
                    resolver,
                    enumerate_roots,
                    pinned,
                    &mut answers,
                    finalizers,
                ) {
                    return false;
                }
                second.top = answers[1].top;
                second.free = answers[1].free;
            }
        }
        self.top = answers[0].top;
        self.free = answers[0].free;
        true
    }

    /// Allocates from `first` and then from `second`, and when the object fits in neither, runs
    /// `collect` over both once and tries again in the same order. Answers the payload pointer, or
    /// null when the object fits nowhere after the collection or `collect` declined.
    ///
    /// This is the order a heap with a second segment keeps: the first segment is the faster memory,
    /// so it serves every object it can hold, and the second takes what the first cannot.
    ///
    /// # Safety
    /// As [`Self::alloc`]: `type_desc` must be a valid [`DeviceTypeDesc`] address the backend emitted.
    #[cfg(any(test, feature = "second-segment"))]
    pub unsafe fn alloc_spanning(
        first: &mut DeviceHeap,
        mut second: Option<&mut DeviceHeap>,
        payload_size: u32,
        type_desc: *const DeviceTypeDesc,
        collect: impl FnOnce(&mut DeviceHeap, Option<&mut DeviceHeap>) -> bool,
    ) -> *mut u8 {
        if let Some(found) =
            unsafe { Self::alloc_in_either(first, second.as_deref_mut(), payload_size, type_desc) }
        {
            return found;
        }
        if !collect(first, second.as_deref_mut()) {
            return core::ptr::null_mut();
        }
        unsafe { Self::alloc_in_either(first, second, payload_size, type_desc) }
            .unwrap_or(core::ptr::null_mut())
    }

    /// One attempt of [`Self::alloc_spanning`]: `first`, then `second`.
    ///
    /// # Safety
    /// As [`Self::alloc`].
    #[cfg(any(test, feature = "second-segment"))]
    unsafe fn alloc_in_either(
        first: &mut DeviceHeap,
        second: Option<&mut DeviceHeap>,
        payload_size: u32,
        type_desc: *const DeviceTypeDesc,
    ) -> Option<*mut u8> {
        if let Some(reference) = unsafe { first.alloc(payload_size, type_desc) } {
            return Some(first.payload_ptr(reference));
        }
        let second = second?;
        let reference = unsafe { second.alloc(payload_size, type_desc) }?;
        Some(second.payload_ptr(reference))
    }

    /// [`Self::collect`], with `pinned` naming the payload addresses (region-relative, as a
    /// [`Ref`] carries them) of objects the compaction must leave WHERE THEY ARE -- what a C#
    /// `fixed` statement's holder slot promises. See [`crate::heap::Heap::collect_with_pins`] for
    /// the semantics and the space cost; the engine is the same one.
    #[cfg(all(feature = "gc-collect", feature = "host-heap"))]
    pub fn collect_with_pins<R>(&mut self, enumerate_roots: R, pinned: &[u32])
    where
        R: FnMut(&mut dyn FnMut(&mut Ref)),
    {
        let top = self.top;
        self.free = 0;
        self.top = mark_compact(
            self.region,
            self.base,
            top,
            &PtrResolver,
            enumerate_roots,
            &mut crate::heap::no_interior_refs,
            pinned,
        );
    }

    /// Collects using the live AOT call stack, for the safepoint-collect path: walks the
    /// frames from the top safepoint (`top_sp` = SP-at-the-call, `top_return_pc` = the
    /// safepoint return address) down through each caller via `stack_maps`, reclaims the
    /// unreachable, compacts the survivors, and writes every relocated reference back
    /// into `stack`. Pinned roots (a `fixed` statement's holder slot) keep their addresses.
    ///
    /// The walk itself is the SHARED one ([`crate::heap::visit_stack_roots`]) rather than a second
    /// copy of it: the host rehearsal and the device collection must not be able to walk
    /// differently, and only the heap's type lookup differs (pointer, not table index).
    #[cfg(all(feature = "gc-collect", feature = "host-heap"))]
    pub fn collect_stack(
        &mut self,
        stack: &mut [u8],
        top_sp: u32,
        top_return_pc: u32,
        stack_maps: &StackMapTable,
    ) {
        let pinned = crate::heap::pinned_stack_roots(stack, top_sp, top_return_pc, stack_maps);
        self.collect_with_pins(
            |visit| {
                crate::heap::visit_stack_roots(stack, top_sp, top_return_pc, stack_maps, visit)
            },
            &pinned,
        );
    }

    /// The inverse of [`Self::payload_ptr`]: the [`Ref`] naming the object whose payload the
    /// backend's emitted code is holding at `payload`. A null pointer maps to the null reference.
    ///
    /// **A ROOT REPORTER NEEDS THIS AND CANNOT WRITE IT ITSELF.** What a stack walk finds in a
    /// frame slot is a RAW PAYLOAD POINTER, because that is what the emitted code stores; what the
    /// collector marks and relocates is a [`Ref`]. On a device the two are the same number, but on
    /// a host whose real base does not fit a `u32` the heap reasons in a SYNTHESIZED space (see
    /// [`Self::base_of`]), and the delta between the two is the heap's own business. Exposing the
    /// conversion here keeps every caller from reproducing it -- and reproducing it is how a root
    /// reporter comes to mark the wrong address, which reclaims a live object and reports nothing.
    #[must_use]
    pub fn reference_at(&self, payload: *mut u8) -> Ref {
        if payload.is_null() {
            Ref::NULL
        } else {
            let offset = (payload as usize).wrapping_sub(self.base_ptr() as usize) as u32;
            Ref(self.base.wrapping_add(offset))
        }
    }

    /// Turns a payload offset (a [`Ref`]) into the real `*mut u8` the backend's emitted
    /// code uses, by adding the region base. The null reference maps to a null pointer.
    #[must_use]
    pub fn payload_ptr(&self, reference: Ref) -> *mut u8 {
        if reference.is_null() {
            core::ptr::null_mut()
        } else {
            unsafe { self.base_ptr().add((reference.0 - self.base) as usize) }
        }
    }

}


/// The storage one segment's collection works in, which the embedder owns and sizes.
#[cfg(feature = "gc-collect")]
pub struct SegmentScratch<'a> {
    /// The mark bitmap: at least [`DeviceHeap::mark_words`] words for the segment. A shorter one
    /// refuses the collection.
    pub marks: &'a mut [u32],
    /// The forwarding index: `forwarding_index_words_for` words for the segment's region, or empty
    /// for none. Without one the collection is the same and finds each survivor's new place by
    /// replaying the segment from its base, which costs the number of references times the number of
    /// objects; with one it replays a chunk.
    pub index: &'a mut [u32],
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use alloc::vec;
    use alloc::vec::Vec;

    #[cfg(feature = "gc-collect")]
    #[test]
    fn only_the_private_weak_cell_has_a_weak_slot() {
        let cell = DeviceTypeDesc::weak_cell();
        assert_eq!((cell.payload_size, cell.nrefs), (4, 0));
        let mut offsets = Vec::new();
        DeviceTypeDesc::weak_offsets(cell, &mut |offset| offsets.push(offset));
        assert_eq!(offsets, [0]);

        // A word of ordinary data can have the same descriptor contents.
        let ordinary = DeviceTypeDesc {
            payload_size: 4,
            nrefs: 0,
            type_tag: 0,
            base_ptr: 0,
            ref_offsets: [0],
        };
        DeviceTypeDesc::weak_offsets(&ordinary, &mut |_| panic!("ordinary data treated as weak"));
    }

    /// A backend-shaped type descriptor built on the host, leaked so its address is stable (the
    /// object header stores that address, exactly as on device).
    ///
    /// **Built from the EMITTER's shape, deliberately.** Writing a two-word
    /// header -- the READER's assumption -- so every test here compared the reader against a
    /// replica of itself and passed while the reader disagreed with both backends. One of them was
    /// even named for the property it was not checking. The words below mirror what both emitters
    /// write (`riscv32.rs`'s `emit_type_desc` and `arm32.rs`'s descriptor-emission loop); if the
    /// emitted header ever changes, these tests must fail, and that is the point.
    fn make_desc(payload_size: u32, ref_offsets: &[u32]) -> *const DeviceTypeDesc {
        let mut words: Vec<u32> = Vec::with_capacity(4 + ref_offsets.len());
        words.push(payload_size);
        words.push(ref_offsets.len() as u32);
        words.push(FNV_TAG_PLACEHOLDER);
        words.push(0);
        words.extend_from_slice(ref_offsets);
        let leaked: &'static [u32] = Box::leak(words.into_boxed_slice());
        leaked.as_ptr().cast::<DeviceTypeDesc>()
    }

    /// A non-zero stand-in for the `type_tag` word, chosen to look like the FNV hash it really is:
    /// if the reader ever slips back to a two-word header it will read THIS as `ref_offsets[0]`,
    /// and an offset that large walks straight out of any payload -- so the mistake surfaces as a
    /// failure here rather than as a wild trace on silicon.
    const FNV_TAG_PLACEHOLDER: u32 = 0x811C_9DC5;

    /// A fixed raw region for the device heap, leaked so its pointer is `'static`.
    fn make_region(len: usize) -> (*mut u8, usize) {
        let buf: &'static mut [u8] = Box::leak(vec![0u8; len].into_boxed_slice());
        (buf.as_mut_ptr(), len)
    }

    #[test]
    fn device_type_desc_layout_matches_the_backend_wire_blob() {
        assert_eq!(core::mem::offset_of!(DeviceTypeDesc, payload_size), 0);
        assert_eq!(core::mem::offset_of!(DeviceTypeDesc, nrefs), 4);
        assert_eq!(core::mem::offset_of!(DeviceTypeDesc, type_tag), 8);
        assert_eq!(core::mem::offset_of!(DeviceTypeDesc, base_ptr), 12);
        assert_eq!(core::mem::offset_of!(DeviceTypeDesc, ref_offsets), 16);
        assert_eq!(DeviceTypeDesc::REF_OFFSETS_BASE, 16);
        assert_eq!(
            DeviceTypeDesc::REF_OFFSETS_BASE,
            core::mem::offset_of!(DeviceTypeDesc, ref_offsets),
            "the ref_offsets constant and the declared layout must not drift apart"
        );
    }

    #[test]
    fn a_descriptor_carrying_a_type_tag_does_not_leak_it_into_the_ref_offsets() {
        let desc = make_desc(12, &[0, 4, 8]);
        let read: Vec<u32> = (0..unsafe { (*desc).nrefs })
            .map(|i| unsafe { DeviceTypeDesc::ref_offset(desc, i) })
            .collect();
        assert_eq!(read, vec![0, 4, 8], "the tag must not appear among the reference offsets");
        assert!(
            !read.contains(&FNV_TAG_PLACEHOLDER),
            "reading the tag as an offset is the exact defect this pins"
        );
    }

    #[test]
    fn descriptor_accessors_read_payload_size_and_every_inline_ref_offset() {
        let desc = make_desc(12, &[0, 4, 8]);
        assert_eq!(unsafe { (*desc).payload_size }, 12);
        assert_eq!(unsafe { (*desc).nrefs }, 3);
        let mut seen: Vec<u32> = Vec::new();
        for i in 0..3 {
            seen.push(unsafe { DeviceTypeDesc::ref_offset(desc, i) });
        }
        assert_eq!(seen, vec![0, 4, 8]);
    }

    #[test]
    fn from_raw_reserves_the_null_word_and_alloc_lays_out_objects_at_aligned_offsets() {
        let leaf = make_desc(4, &[]);
        let pad = make_desc(5, &[]);
        let (base, len) = make_region(128);
        let mut heap = unsafe { DeviceHeap::from_raw(base, len) };
        assert_eq!(heap.top(), ALIGN);

        let a = unsafe { heap.alloc(4, leaf) }.unwrap();
        assert_eq!(a, Ref(heap.base() + ALIGN + HEADER_SIZE));
        assert_eq!(heap.payload_ptr(a), unsafe { base.add((a.0 - heap.base()) as usize) });
        assert_eq!(heap.top(), ALIGN + HEADER_SIZE + 4);
        assert_eq!(unsafe { core::slice::from_raw_parts(heap.payload_ptr(a), 4) }, &[0u8; 4]);

        let b = unsafe { heap.alloc(5, pad) }.unwrap();
        assert_eq!(b, Ref(heap.base() + ALIGN + 2 * HEADER_SIZE + 4));
        assert_eq!(heap.top(), ALIGN + 2 * HEADER_SIZE + 4 + 8);
        assert!(heap.payload_ptr(Ref::NULL).is_null());
    }

    #[test]
    fn alloc_returns_none_when_the_object_does_not_fit() {
        let leaf = make_desc(4, &[]);
        let (base, len) = make_region((ALIGN + HEADER_SIZE + 4) as usize);
        let mut heap = unsafe { DeviceHeap::from_raw(base, len) };
        assert!(unsafe { heap.alloc(4, leaf) }.is_some());
        assert!(unsafe { heap.alloc(4, leaf) }.is_none());
    }


    /// Word 0 of a single-dimensional array descriptor.
    const ARRAY_RANK1: u32 = ARRAY_DESC_MARK | 1;

    #[test]
    fn array_descriptor_constants_are_the_emitted_ones() {
        assert_eq!(ARRAY_DESC_MARK & ARRAY_DESC_MARK_MASK, ARRAY_DESC_MARK);
        for rank in 1..=4u32 {
            let word0 = ARRAY_DESC_MARK | rank;
            assert_eq!(array_shape(word0, 0), Some((rank, 0)), "rank {rank}");
        }
        assert_eq!(array_shape(0, 0), None);
        assert_eq!(array_shape(12, 2), None);
        assert_eq!(array_shape(0x00FF_FFFF, 0), None);

        let widths = [
            (ELEMENT_KIND_REFERENCE, Some(4)),
            (1, Some(1)),
            (2, Some(1)),
            (3, Some(2)),
            (4, Some(2)),
            (5, Some(4)),
            (6, Some(8)),
            (7, Some(4)),
            (8, Some(8)),
            (9, None),
            (ELEMENT_KIND_OPAQUE, None),
        ];
        for (kind, width) in widths {
            assert_eq!(element_width(kind), width, "element kind {kind}");
        }
    }

    /// A `Nullable<T>` array is strided and scanned exactly as a struct array is: through its element
    /// type's descriptor, never by a width of its own kind.
    #[test]
    fn a_nullable_element_is_strided_and_scanned_as_a_struct() {
        assert!(is_struct_element(ELEMENT_KIND_OPAQUE));
        assert!(
            is_struct_element(ELEMENT_KIND_NULLABLE),
            "a Nullable<T> element is a struct element"
        );
        assert!(!is_struct_element(ELEMENT_KIND_REFERENCE));
        assert!(!is_struct_element(ELEMENT_KIND_UTF16_STRING));
        for kind in 1..=8u32 {
            assert!(!is_struct_element(kind), "primitive element kind {kind}");
        }
        assert_eq!(element_width(ELEMENT_KIND_NULLABLE), None);
        assert!(!(1..=8).contains(&ELEMENT_KIND_NULLABLE));
        assert_ne!(ELEMENT_KIND_NULLABLE, ELEMENT_KIND_OPAQUE);
        assert_ne!(ELEMENT_KIND_NULLABLE, ELEMENT_KIND_UTF16_STRING);
        assert_eq!(ELEMENT_KIND_NULLABLE, 0xFD);
    }

    #[test]
    fn an_array_is_sized_from_its_element_count_not_from_word_zero() {
        assert_eq!(payload_extent(ARRAY_RANK1, 5, &[3]), 16);
        assert_eq!(payload_extent(ARRAY_RANK1, 2, &[7]), 11);
        assert_eq!(payload_extent(ARRAY_RANK1, 4, &[5]), 14);
        assert_eq!(payload_extent(ARRAY_RANK1, ELEMENT_KIND_UTF16_STRING, &[5]), 16);
        assert_eq!(payload_extent(ARRAY_RANK1, ELEMENT_KIND_UTF16_STRING, &[0]), 6);
        assert_eq!(payload_extent(ARRAY_RANK1, 6, &[2]), 20);
        assert_eq!(payload_extent(ARRAY_RANK1, ELEMENT_KIND_REFERENCE, &[4]), 20);
        assert_eq!(payload_extent(ARRAY_RANK1, 5, &[0]), 4);
    }

    /// AN ARRAY OF STRUCTS IS STRIDED AND SCANNED BY ITS ELEMENT TYPE: `stride` bytes per element
    /// after the dimension words, and each element's references at its own type's offsets.
    ///
    /// The descriptor words are read on the device, where a header holds a 32-bit address; this pins
    /// the arithmetic both answers are built from.
    #[cfg(feature = "gc-collect")]
    #[test]
    fn an_array_of_structs_is_strided_and_scanned_by_its_element_type() {
        assert_eq!(array_extent(1, 12, &[3]), 4 + 3 * 12);
        assert_eq!(array_extent(2, 12, &[2, 3]), 8 + 6 * 12);

        let element_refs = [0u32, 8];
        let ref_at = |r: u32| element_refs[r as usize];
        let mut seen = Vec::new();
        for_each_struct_array_ref_offset(1, 12, &[3], 2, &ref_at, &mut |offset| seen.push(offset));
        assert_eq!(seen, vec![4, 12, 16, 24, 28, 36], "every element's references, element by element");

        seen.clear();
        for_each_struct_array_ref_offset(2, 12, &[2, 3], 2, &ref_at, &mut |offset| seen.push(offset));
        assert_eq!(seen.len(), 12, "a rank-2 array scans every one of its six elements");
        assert_eq!(seen[0], 8, "past both dimension words");

        seen.clear();
        for_each_struct_array_ref_offset(1, 8, &[100], 0, &ref_at, &mut |offset| seen.push(offset));
        assert!(seen.is_empty());
    }

    #[test]
    fn the_collector_sizes_an_array_exactly_as_the_emitted_allocation_site_does() {
        for (kind, element_size) in [(ELEMENT_KIND_REFERENCE, 4), (1, 1), (2, 1), (3, 2), (4, 2), (5, 4), (6, 8), (7, 4), (8, 8)] {
            for length in [0u32, 1, 3, 64] {
                let emitted = length * element_size + 4;
                assert_eq!(
                    payload_extent(ARRAY_RANK1, kind, &[length]),
                    emitted,
                    "element kind {kind}, length {length}",
                );
            }
        }
    }

    #[test]
    fn a_class_is_still_sized_from_word_zero() {
        assert_eq!(payload_extent(12, 2, &[0xDEAD_BEEF]), 12);
        assert_eq!(payload_extent(0, 0, &[0xDEAD_BEEF]), 0);
    }

    /// An array descriptor now carries `System.Array`'s VTABLE, laid BEFORE its words so that a
    /// virtual call on an array receiver has somewhere to dispatch. That moves the SYMBOL by the
    /// vtable span and leaves word 0 where it was, and this pins the half of it that is the
    /// collector's: the descriptor is read AT THE ADDRESS IT IS GIVEN, so whatever sits in front
    /// of it cannot change a footprint.
    ///
    /// The vtable words here are CODE-POINTER shaped on purpose, because that is the failure the
    /// arrangement invites: if an allocation site ever handed over the symbol instead of word 0,
    /// word 0 would be read out of the last vtable slot and `payload_extent` would take a function
    /// address for `MARK | rank`. The assertions below show that value is neither a plausible
    /// footprint nor even a recognizable array shape, so the mistake cannot degrade quietly.
    ///
    /// The OTHER half -- that the emitted site really does pass word 0 -- is the backend's, and
    /// they red-proved it both ways (forcing the vtable empty, and dropping the vtable span from
    /// the relocation, each fails their pin). This side owns only "reading is position-independent".
    #[test]
    fn a_vtable_laid_before_a_descriptor_cannot_change_what_the_collector_reads() {
        const CODE_POINTER: u32 = 0x1000_0164;
        let words: Vec<u32> = vec![
            CODE_POINTER,
            CODE_POINTER + 4,
            ARRAY_RANK1,
            5,
            FNV_TAG_PLACEHOLDER,
            0,
        ];
        let leaked: &'static [u32] = Box::leak(words.into_boxed_slice());
        let desc = leaked[2..].as_ptr().cast::<DeviceTypeDesc>();

        let (word0, word1) = unsafe { DeviceTypeDesc::header_words(desc) };
        assert_eq!(
            (word0, word1),
            (ARRAY_RANK1, 5),
            "the reader must start at word 0, not at the symbol the vtable now begins"
        );
        assert_eq!(payload_extent(word0, word1, &[3]), 16, "int[3] is still 4 + 3 * 4");

        assert_eq!(
            array_shape(leaked[1], leaked[2]),
            None,
            "a vtable slot must not be mistakable for an array descriptor's word 0"
        );
    }

    #[cfg(feature = "gc-collect")]
    fn collected_ref_offsets(word1: u32, length: u32) -> Vec<u32> {
        let mut seen: Vec<u32> = Vec::new();
        for_each_array_ref_offset(1, word1, &[length], &mut |offset| seen.push(offset));
        seen
    }

    #[test]
    #[cfg(feature = "gc-collect")]
    fn pointer_elements_take_one_word_and_never_keep_an_object_alive() {
        let kind = 0xFC;
        assert!(!is_struct_element(kind));
        assert_eq!(payload_extent(ARRAY_RANK1, kind, &[0]), 4);
        assert_eq!(payload_extent(ARRAY_RANK1, kind, &[3]), 16);
        assert_eq!(payload_extent(ARRAY_DESC_MARK | 2, kind, &[2, 3]), 32);
        assert!(collected_ref_offsets(kind, 3).is_empty());
        for_each_array_ref_offset(2, kind, &[2, 3], &mut |_| panic!("traced a raw pointer"));
    }

    #[test]
    #[cfg(feature = "gc-collect")]
    fn a_reference_array_traces_every_element_slot() {
        assert_eq!(collected_ref_offsets(ELEMENT_KIND_REFERENCE, 3), vec![4, 8, 12]);
        assert_eq!(collected_ref_offsets(ELEMENT_KIND_REFERENCE, 0), Vec::<u32>::new());
    }

    #[test]
    #[cfg(feature = "gc-collect")]
    fn a_primitive_array_yields_no_reference_slots() {
        for kind in [1u32, 2, 3, 4, 5, 6, 7, 8] {
            assert_eq!(collected_ref_offsets(kind, 4), Vec::<u32>::new(), "element kind {kind}");
        }
    }

    #[test]
    #[should_panic(expected = "value-type elements")]
    fn a_value_type_array_is_refused_rather_than_mis_strided() {
        let _ = payload_extent(ARRAY_RANK1, ELEMENT_KIND_OPAQUE, &[3]);
    }

    /// A rank-N array is sized from the PRODUCT of its dimensions, and the elements begin after all
    /// N of them.
    ///
    /// The interface carries the dimensions for that: a single payload word is a vector's length
    /// and cannot be a product.
    ///
    #[test]
    fn a_rank_n_array_is_sized_from_the_product_of_its_dimensions() {
        assert_eq!(payload_extent(ARRAY_DESC_MARK | 2, 5, &[2, 3]), 32);
        assert_eq!(payload_extent(ARRAY_DESC_MARK | 2, 5, &[3, 2]), 32);
        assert_eq!(payload_extent(ARRAY_DESC_MARK | 3, 2, &[2, 3, 4]), 36);
        assert_eq!(payload_extent(ARRAY_DESC_MARK | 2, 5, &[0, 7]), 8);
        assert_eq!(payload_extent(ARRAY_RANK1, 5, &[3]), 16);
    }

    /// A rank-2 array of REFERENCES yields every element slot, past both dimension words.
    #[cfg(feature = "gc-collect")]
    #[test]
    fn a_rank_two_reference_array_yields_every_element_slot() {
        let mut seen: Vec<u32> = Vec::new();
        for_each_array_ref_offset(2, ELEMENT_KIND_REFERENCE, &[2, 3], &mut |o| seen.push(o));
        assert_eq!(seen, vec![8, 12, 16, 20, 24, 28]);
    }

    #[test]
    #[should_panic(expected = "addressable range")]
    fn an_array_whose_footprint_overflows_is_refused() {
        let _ = payload_extent(ARRAY_RANK1, 6, &[u32::MAX / 4]);
    }

    /// A MARK BITMAP TOO SMALL FOR THE REGION REFUSES, HAVING MOVED NOTHING.
    ///
    /// This is the one property of [`DeviceHeap::collect_no_alloc`] that can be asserted on a 64-bit
    /// host, and the reason is structural rather than an omission.
    #[cfg(feature = "gc-collect")]
    #[test]
    fn a_short_mark_bitmap_refuses_to_collect_and_changes_nothing() {
        let (base, len) = make_region(1024);
        let mut heap = unsafe { DeviceHeap::from_raw(base, len) };
        let before_top = heap.top();

        let mut too_small = [0u32; 1];
        assert!(
            heap.mark_words() > too_small.len(),
            "the buffer must actually be short, or this asserts nothing"
        );
        let collected = heap.collect_no_alloc(
            |_visit| {},
            &[],
            SegmentScratch { marks: &mut too_small, index: &mut [] },
        );

        assert!(!collected, "a bitmap short of the region must refuse to collect");
        assert_eq!(
            heap.top(),
            before_top,
            "a refusal must leave the bump pointer where it was"
        );
    }

    /// ALLOCATION TAKES THE FIRST FREE BLOCK THAT HOLDS IT, AND ONLY THEN BUMPS.
    ///
    /// The chain is laid out by hand: a collection here would need descriptors that a 64-bit host
    /// cannot address through a 32-bit header word. The engine's own tests cover how a collection
    /// builds the chain; this covers how an allocation carves it.
    #[cfg(feature = "gc-collect")]
    #[test]
    fn allocation_takes_the_first_free_block_that_holds_it_before_bumping() {
        use crate::heap::FREE_BLOCK;
        let word = |heap: &DeviceHeap, at: u32| {
            let at = at as usize;
            u32::from_le_bytes(heap.region[at..at + 4].try_into().unwrap())
        };
        let put = |heap: &mut DeviceHeap, at: usize, value: u32| {
            heap.region[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        let (base, len) = make_region(256);
        let mut heap = unsafe { DeviceHeap::from_raw(base, len) };
        put(&mut heap, 16, FREE_BLOCK | 12);
        put(&mut heap, 20, 48);
        put(&mut heap, 48, FREE_BLOCK | 24);
        heap.top = 128;
        heap.free = 16;
        let four = make_desc(4, &[]);
        let offset = |heap: &DeviceHeap, r: Ref| r.0 - heap.base();

        let a = unsafe { heap.alloc(4, four) }.unwrap();
        assert_eq!(offset(&heap, a), 16 + HEADER_SIZE);
        assert_eq!(word(&heap, 20), 0, "the block's old link word is the new payload and must read zero");
        assert_eq!(word(&heap, 24), FREE_BLOCK | 4, "the four-byte remainder must stay walkable");
        assert_eq!(heap.free, 48, "and must leave the chain");

        let b = unsafe { heap.alloc(4, four) }.unwrap();
        assert_eq!(offset(&heap, b), 48 + HEADER_SIZE);
        assert_eq!(word(&heap, 56), FREE_BLOCK | 16);
        assert_eq!(word(&heap, 60), 0, "the remainder inherits the end of the chain");
        assert_eq!(heap.free, 56);

        let c = unsafe { heap.alloc(40, make_desc(40, &[])) }.unwrap();
        assert_eq!(offset(&heap, c), 128 + HEADER_SIZE);
        assert_eq!(heap.top(), 128 + HEADER_SIZE + 40);

        let d = unsafe { heap.alloc(12, make_desc(12, &[])) }.unwrap();
        assert_eq!(offset(&heap, d), 56 + HEADER_SIZE);
        assert_eq!(heap.free, 0, "an exact fit must unlink the block");
        assert_eq!(word(&heap, 60), 0, "and clear the link its payload now covers");
    }

    /// THE FREE FIGURE IS EVERY BYTE AN ALLOCATION COULD STILL TAKE: what lies above the bump pointer,
    /// and each free block in the chain, headers counted, as a request's footprint counts its own. A
    /// header-only remainder is out of the chain, and so out of the figure, until a collection.
    #[cfg(feature = "gc-collect")]
    #[test]
    fn the_free_figure_counts_the_tail_and_every_chained_block() {
        use crate::heap::FREE_BLOCK;
        let put = |heap: &mut DeviceHeap, at: usize, value: u32| {
            heap.region[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        let (base, len) = make_region(256);
        let mut heap = unsafe { DeviceHeap::from_raw(base, len) };
        assert_eq!(heap.free_bytes(), 256 - ALIGN, "a new heap: all but the reserved null word");
        put(&mut heap, 16, FREE_BLOCK | 12);
        put(&mut heap, 20, 48);
        put(&mut heap, 48, FREE_BLOCK | 24);
        heap.top = 128;
        heap.free = 16;
        assert_eq!(heap.free_bytes(), 128 + 12 + 24, "the tail and both blocks");
        let _ = unsafe { heap.alloc(4, make_desc(4, &[])) }.unwrap();
        assert_eq!(heap.free_bytes(), 128 + 24, "the remainder left the chain");
        let _ = unsafe { heap.alloc(40, make_desc(40, &[])) }.unwrap();
        assert_eq!(heap.free_bytes(), 128 - 44 + 24);
    }

    /// The bitmap size a caller must provide is derived from the REGION, not from what is in use --
    /// so one buffer taken at startup serves every collection the program will run.
    #[cfg(feature = "gc-collect")]
    #[test]
    fn the_mark_bitmap_is_sized_from_the_whole_region() {
        let (base, len) = make_region(1024);
        let heap = unsafe { DeviceHeap::from_raw(base, len) };
        assert_eq!(heap.mark_words(), 8);
    }

    /// A heap with a SECOND SEGMENT, as the host can hold one: the first at the SRAM address and the
    /// second BELOW it, where the RP2350 maps its PSRAM, each `len` bytes. Headers are table indices,
    /// so a test collects through a [`crate::heap::TableResolver`]; nothing here dereferences one.
    fn two_segments(len: usize) -> (DeviceHeap, DeviceHeap) {
        let (first, _) = make_region(len);
        let (second, _) = make_region(len);
        unsafe {
            (
                DeviceHeap::from_raw(first, len),
                based_at(DeviceHeap::from_raw(second, len), 0x1100_0000),
            )
        }
    }

    /// `heap` with its address space moved to `base`, before anything is allocated: what a host test
    /// needs to hold two segments at once, since `DeviceHeap::base_of` gives every host region
    /// [`DeviceHeap::HOST_BASE`].
    fn based_at(mut heap: DeviceHeap, base: u32) -> DeviceHeap {
        assert_eq!(heap.top, ALIGN, "a heap is re-based only while it is empty");
        heap.base = base;
        heap
    }

    /// A table index posing as a descriptor address, which is all `alloc` does with one: store it.
    fn table_type(index: u32) -> *const DeviceTypeDesc {
        index as usize as *const DeviceTypeDesc
    }

    /// The word at `at` in whichever of the two heaps holds that address.
    fn word_in(heaps: [&DeviceHeap; 2], at: u32) -> u32 {
        let heap = heaps
            .into_iter()
            .find(|h| at >= h.base() && ((at - h.base()) as usize) < h.region.len())
            .unwrap();
        let p = heap.payload_ptr(Ref(at));
        unsafe { p.cast::<u32>().read_unaligned() }
    }

    /// Writes `value` at `at`, an address in `heap`.
    fn put_in(heap: &DeviceHeap, at: u32, value: u32) {
        unsafe {
            heap.payload_ptr(Ref(at))
                .cast::<u32>()
                .write_unaligned(value)
        }
    }

    /// THE FIRST SEGMENT SERVES EVERY OBJECT IT CAN HOLD, AND THE SECOND TAKES THE REST, with no
    /// collection while either has room.
    #[test]
    fn allocation_fills_the_first_segment_then_the_second() {
        let (mut first, mut second) = two_segments(20);
        let mut landed = Vec::new();
        for _ in 0..4 {
            let p = unsafe {
                DeviceHeap::alloc_spanning(
                    &mut first,
                    Some(&mut second),
                    4,
                    table_type(0),
                    |_, _| panic!("no collection while a segment has room"),
                )
            };
            landed.push(p);
        }
        let in_first = |p: *mut u8| first.region.as_ptr_range().contains(&(p as *const u8));
        assert!(
            in_first(landed[0]) && in_first(landed[1]),
            "the first two land in the first segment"
        );
        assert!(
            !in_first(landed[2]) && !in_first(landed[3]),
            "the next two spill into the second"
        );
        assert_eq!(
            second.reference_at(landed[2]),
            Ref(0x1100_0000 + ALIGN + HEADER_SIZE)
        );
    }

    /// OUT OF MEMORY IN BOTH SEGMENTS RUNS ONE COLLECTION OVER BOTH, AND THE RETRY LANDS. A live pair
    /// that refers across the segments survives it intact, its references rewritten, and the garbage
    /// in each segment is what the retry reuses.
    #[cfg(all(feature = "gc-collect", feature = "host-heap"))]
    #[test]
    fn out_of_memory_in_both_collects_over_both_then_the_retry_lands() {
        use crate::heap::{RootKind, TableResolver, TypeDesc};
        let descs = vec![
            TypeDesc {
                payload_size: 4,
                ref_offsets: Vec::new(),
                tagged_offsets: Vec::new(),
            },
            TypeDesc {
                payload_size: 4,
                ref_offsets: vec![0],
                tagged_offsets: Vec::new(),
            },
        ];
        let weak = alloc::collections::BTreeMap::new();
        let resolver = TableResolver {
            type_descs: &descs,
            weak_offsets: &weak,
        };
        let (mut first, mut second) = two_segments(20);
        let (_garbage_first, a, _garbage_second, b) = unsafe {
            (
                first.alloc(4, table_type(0)).unwrap(),
                first.alloc(4, table_type(1)).unwrap(),
                second.alloc(4, table_type(0)).unwrap(),
                second.alloc(4, table_type(1)).unwrap(),
            )
        };
        put_in(&first, a.0, b.0);
        put_in(&second, b.0, a.0);

        let mut roots = [a];
        let (mut marks, mut second_marks) = ([0u32; 8], [0u32; 8]);
        let (mut index, mut second_index) = ([0u32; 2], [0u32; 2]);
        let mut collections = 0;
        let p = unsafe {
            DeviceHeap::alloc_spanning(&mut first, Some(&mut second), 4, table_type(0), |f, s| {
                collections += 1;
                f.collect_spanning_with(
                    &resolver,
                    s.map(|heap| (heap, SegmentScratch {
                        marks: &mut second_marks,
                        index: &mut second_index,
                    })),
                    |visit: &mut dyn FnMut(&mut Ref, RootKind)| {
                        for root in &mut roots {
                            visit(root, RootKind::Object);
                        }
                    },
                    &[],
                    SegmentScratch {
                        marks: &mut marks,
                        index: &mut index,
                    },
                    (),
                )
            })
        };
        assert_eq!(collections, 1, "one collection, over both segments");
        assert!(
            !p.is_null(),
            "the retry must land after the garbage is reclaimed"
        );
        let a = roots[0];
        assert_eq!(
            a,
            Ref(DeviceHeap::HOST_BASE + ALIGN + HEADER_SIZE),
            "a slid down in the first segment"
        );
        assert_eq!(
            first.reference_at(p),
            Ref(a.0 + 8),
            "and the new object took the space above it"
        );
        let b = word_in([&first, &second], a.0);
        assert_eq!(
            b,
            0x1100_0000 + ALIGN + HEADER_SIZE,
            "a's field names b, slid down in the second segment"
        );
        assert_eq!(
            word_in([&first, &second], b),
            a.0,
            "b's field names a's new place"
        );
        assert_eq!(second.top(), ALIGN + 8, "the second segment kept b alone");
    }

    #[cfg(all(feature = "gc-collect", feature = "host-heap"))]
    #[test]
    fn an_allocation_retry_preserves_the_objects_waiting_for_finalizers() {
        use crate::finalization::Record;
        use crate::heap::{TableResolver, TypeDesc};
        let resolver = TableResolver {
            type_descs: &[TypeDesc {
                payload_size: 4,
                ref_offsets: Vec::new(),
                tagged_offsets: Vec::new(),
            }],
            weak_offsets: &alloc::collections::BTreeMap::new(),
        };
        for spanning in [false, true] {
            let (mut first, mut second) = two_segments(20);
            let mut storage = [Record::EMPTY; 2];
            let mut registry = Finalizers::new(&mut storage);
            let count = if spanning { 2 } else { 1 };
            let mut moved = [Ref::NULL; 2];
            for (i, heap) in [&mut first, &mut second].into_iter().take(count).enumerate() {
                // The header is a table index. Only the table resolver reads it.
                let object = unsafe {
                    moved[i] = heap.alloc(4, table_type(0)).unwrap();
                    heap.alloc(4, table_type(0)).unwrap()
                };
                put_in(heap, object.0, 12 + i as u32);
                assert!(registry.register(object));
            }
            let mut collections = 0;
            let collect = |heap: &mut DeviceHeap, other: Option<&mut DeviceHeap>| {
                collections += 1;
                let second_scratch = SegmentScratch { marks: &mut [0], index: &mut [0; 2] };
                heap.collect_spanning_with(
                    &resolver,
                    other.map(|heap| (heap, second_scratch)),
                    |_| {},
                    &[],
                    SegmentScratch { marks: &mut [0], index: &mut [0; 2] },
                    &mut registry,
                )
            };
            // The retry allocates another object with the same table index.
            let fresh = unsafe {
                DeviceHeap::alloc_spanning(
                    &mut first,
                    spanning.then_some(&mut second),
                    4,
                    table_type(0),
                    collect,
                )
            };
            assert_eq!(collections, 1);
            assert_eq!(first.reference_at(fresh), Ref(moved[0].0 + 8));
            for (i, expected) in moved.into_iter().take(count).enumerate() {
                assert_eq!(registry.take_ready(), Some(expected));
                assert_eq!(word_in([&first, &second], expected.0), 12 + i as u32);
                registry.complete();
            }
            assert!(!registry.has_pending());
        }
    }

    /// A DECLINED COLLECTION IS OUT OF MEMORY: nothing was reclaimed, so nothing is retried onto.
    #[test]
    fn a_declined_collection_leaves_the_allocation_out_of_memory() {
        let (mut first, mut second) = two_segments(12);
        let p = unsafe {
            first.alloc(4, table_type(0)).unwrap();
            second.alloc(4, table_type(0)).unwrap();
            DeviceHeap::alloc_spanning(&mut first, Some(&mut second), 4, table_type(0), |_, _| {
                false
            })
        };
        assert!(p.is_null());
    }
}
