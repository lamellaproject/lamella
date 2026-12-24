//! The interpreter's heaps on a board with the rustls client, and the stack
//! of that client's post-quantum key exchange.
//!
//! On a board with PSRAM, the engine's record buffers and certificate copies
//! are at the start of the PSRAM. On a board without it, the end of the SRAM
//! heap is kept for them and for the engine's own allocations, and each
//! session's record queues are smaller.
//!
//! The engine's own heap merges freed neighbours, so that after many
//! sessions it still holds a server's long chain read whole: the engine
//! cannot survive running out of it.
//!
//! Only the interpreter thread on core zero can use the private heap
//! selector. An interrupt or the other core sees the ordinary heap and
//! cannot change the selection, even on restoration of a nested scope.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering, Ordering::Relaxed};
use lamella_heap::{FirstFitHeap, LockedHeap};
use lamella_tls_rustls::Area;

/// The PSRAM kept for the TLS engine's record buffers and certificate
/// copies, at its start. The program's heap takes the rest.
#[cfg(any(feature = "psram-heap", test))]
const RECORD_WINDOW: usize = 1024 * 1024;

/// The record queues of each session on a board without PSRAM, and so the
/// longest chain of certificates a server may send: the client refuses a
/// longer one.
#[cfg(any(not(feature = "psram-heap"), test))]
pub(crate) const SRAM_QUEUES: lamella_tls_rustls::RecordQueues =
    lamella_tls_rustls::RecordQueues::for_handshake_messages_up_to(8 * 1024);

/// On a board without PSRAM, the SRAM kept for the record buffers of one
/// session and for certificate copies: the session's two queues and its
/// output buffer, a copy of the server's certificate, which is no longer
/// than the longest chain the client accepts, and the certificates that the
/// program's configurations pin or present. A second session at once finds
/// no room and does not start.
#[cfg(any(not(feature = "psram-heap"), test))]
const SRAM_RECORD_WINDOW: usize = (SRAM_QUEUES.session_bytes()
    + SRAM_QUEUES.handshake_message_bytes()
    + CONFIGURED_CERTIFICATES
    + 15)
    & !15;

/// The certificates that a program's configurations keep in the record
/// window for the program's whole run: those it pins and those it presents.
#[cfg(any(not(feature = "psram-heap"), test))]
const CONFIGURED_CERTIFICATES: usize = 8 * 1024;

/// On a board without PSRAM, the SRAM kept for the engine's own allocations:
/// its handshake state, its keys, and the server's chain of certificates
/// while the handshake checks it. The engine cannot recover from running out
/// of it, so it has room for the longest chain that fits the queues, which
/// the engine reads whole before it refuses a chain longer than it accepts.
#[cfg(any(not(feature = "psram-heap"), test))]
const SRAM_PRIVATE: usize = 72 * 1024;

/// The stack that the post-quantum key exchange runs on. The firmware's own
/// stack has no room for it beside the interpreter. It holds secrets while an
/// exchange runs, so it is in SRAM and serves nothing else. A board without
/// PSRAM lends the least that the exchange takes.
const EXCHANGE_STACK: usize =
    if cfg!(feature = "psram-heap") { 96 * 1024 } else { lamella_tls_rustls::EXCHANGE_STACK_BYTES };

/// Lend that stack for one exchange. One that comes while another runs gets
/// none, and fails.
pub(crate) fn lend_exchange_stack(run: &mut dyn FnMut(&mut [MaybeUninit<u8>])) {
    #[repr(align(16))]
    struct Stack(UnsafeCell<[MaybeUninit<u8>; EXCHANGE_STACK]>);
    // Safety: IN_USE gives the bytes to one caller at a time.
    unsafe impl Sync for Stack {}
    static STACK: Stack = Stack(UnsafeCell::new([MaybeUninit::zeroed(); EXCHANGE_STACK]));
    static IN_USE: AtomicBool = AtomicBool::new(false);

    if IN_USE.swap(true, Ordering::Acquire) {
        return;
    }
    // Safety: This caller alone has the bytes until it gives them back.
    run(unsafe { &mut *STACK.0.get() });
    IN_USE.store(false, Ordering::Release);
}

fn in_serve_thread() -> bool {
    #[cfg(target_os = "none")]
    let (core, ipsr) = {
        let ipsr: u32;
        // Read the local exception status and SIO CPUID at the start
        // of the SIO block (RP2350 datasheet, section 3.1.2).
        unsafe {
            core::arch::asm!("mrs {}, IPSR", out(reg) ipsr, options(nostack, preserves_flags));
            let core = ptr::read_volatile(crate::rp2350_instances::SIO_BASE as *const u32);
            (core, ipsr)
        }
    };
    #[cfg(not(target_os = "none"))]
    let (core, ipsr) = tests::REGISTERS.get();
    core == 0 && ipsr == 0
}

// A pin interrupt must not spin on a heap lock held by the code it
// interrupts. Mask interrupts only for the individual LockedHeap call.
// The lock itself serializes access across cores.
fn heap_operation<T>(operation: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "none")]
    {
        critical_section::with(|_| operation())
    }
    #[cfg(not(target_os = "none"))]
    operation()
}

pub(crate) struct TlsHeap {
    ordinary: LockedHeap,
    private: FirstFitHeap,
    external: LockedHeap,
    private_base: AtomicUsize,
    private_end: AtomicUsize,
    external_base: AtomicUsize,
    external_end: AtomicUsize,
    use_private: AtomicBool,
}

impl TlsHeap {
    pub(crate) const fn empty() -> Self {
        Self {
            ordinary: LockedHeap::empty(),
            private: FirstFitHeap::empty(),
            external: LockedHeap::empty(),
            private_base: AtomicUsize::new(0),
            private_end: AtomicUsize::new(0),
            external_base: AtomicUsize::new(0),
            external_end: AtomicUsize::new(0),
            use_private: AtomicBool::new(false),
        }
    }

    /// Split the linker's internal heap evenly at boot. The interpreter
    /// cannot exhaust the memory reserved for the TLS engine.
    ///
    /// # Safety
    /// The caller hands over an aligned region satisfying LockedHeap::init
    /// before the first allocation. The region must outlive the heap.
    #[cfg(any(feature = "psram-heap", test))]
    pub(crate) unsafe fn init(&self, base: *mut u8, len: usize) {
        // Match the linker alignment required by LockedHeap.
        let split = (len / 2) & !15;
        // The subregions are disjoint and contained in the supplied span.
        unsafe {
            self.ordinary.init(base, split);
            self.private.init(base.wrapping_add(split), len - split);
        }
        self.private_base.store(base as usize + split, Relaxed);
        self.private_end.store(base as usize + len, Relaxed);
    }

    /// Split the linker's internal heap at boot on a board without PSRAM:
    /// its end is kept for the engine's own allocations and then for its
    /// record buffers and certificate copies, and the program's heap takes
    /// the rest. False when the heap is too small to keep both, and then the
    /// program's heap takes all of it and TLS is unavailable.
    ///
    /// # Safety
    /// As for [`TlsHeap::init`].
    #[cfg(any(not(feature = "psram-heap"), test))]
    pub(crate) unsafe fn init_without_psram(&self, base: *mut u8, len: usize) -> bool {
        let kept = SRAM_PRIVATE + SRAM_RECORD_WINDOW;
        let program = len.checked_sub(kept).map(|bytes| bytes & !15);
        let Some(program) = program.filter(|&bytes| bytes != 0) else {
            // The whole span is aligned for LockedHeap and handed to one heap.
            unsafe { self.ordinary.init(base, len) };
            return false;
        };
        let private = base as usize + program;
        let records = private + SRAM_PRIVATE;
        // The three subregions are disjoint, aligned, and inside the span.
        unsafe {
            self.ordinary.init(base, program);
            self.private.init(private as *mut u8, SRAM_PRIVATE);
            self.external.init(records as *mut u8, SRAM_RECORD_WINDOW);
        }
        self.private_base.store(private, Relaxed);
        self.private_end.store(records, Relaxed);
        self.external_base.store(records, Relaxed);
        self.external_end.store(records + SRAM_RECORD_WINDOW, Relaxed);
        true
    }

    /// Hand over the board's PSRAM. Its start holds the engine's record
    /// buffers and certificate copies, and the program's heap takes the rest,
    /// for blocks that do not fit in the program's part of SRAM.
    ///
    /// # Safety
    /// The window must meet the requirements of LockedHeap::init and
    /// be disjoint from internal RAM.
    #[cfg(any(feature = "psram-heap", test))]
    pub(crate) unsafe fn add_region(&self, base: *mut u8, len: usize) -> bool {
        // At most half of the PSRAM goes to record buffers, and the split
        // keeps the program's part aligned for LockedHeap.
        let records = RECORD_WINDOW.min(len / 2) & !15;
        if self.ready() || records == 0 {
            return false;
        }
        // Boot is single threaded. Publish only the initialized window.
        unsafe {
            self.external.init(base, records);
            // Without a spill region left, the program keeps its SRAM alone.
            self.ordinary.add_region(base.wrapping_add(records), len - records);
        }
        self.external_base.store(base as usize, Relaxed);
        self.external_end.store(base as usize + records, Relaxed);
        true
    }

    pub(crate) fn ready(&self) -> bool {
        self.external_end.load(Relaxed) != 0
    }

    pub(crate) fn select(&self, next: Area) -> Area {
        if !in_serve_thread() {
            return Area::Default;
        }
        if self.use_private.swap(next == Area::Private, Relaxed) {
            Area::Private
        } else {
            Area::Default
        }
    }

    /// Allocate a record or certificate byte array directly in PSRAM.
    /// Release it through this allocator with the same byte capacity.
    pub(crate) fn allocate_buffer(&self, capacity: usize) -> Option<NonNull<u8>> {
        if capacity == 0 || !self.ready() || !in_serve_thread() {
            return None;
        }
        let layout = Layout::array::<u8>(capacity).ok()?;
        // The external heap is ready and the layout is nonempty.
        NonNull::new(heap_operation(|| unsafe { self.external.alloc(layout) }))
    }

    fn owner(&self, p: *mut u8) -> Part {
        let addr = p as usize;
        if (self.private_base.load(Relaxed)..self.private_end.load(Relaxed)).contains(&addr) {
            Part::Private
        } else if (self.external_base.load(Relaxed)..self.external_end.load(Relaxed))
            .contains(&addr)
        {
            Part::External
        } else {
            Part::Ordinary
        }
    }

    /// Allocate in one heap.
    ///
    /// # Safety
    /// As for `GlobalAlloc::alloc`.
    unsafe fn alloc_in(&self, part: Part, layout: Layout) -> *mut u8 {
        heap_operation(|| unsafe {
            match part {
                Part::Ordinary => self.ordinary.alloc(layout),
                Part::Private => self.private.alloc(layout),
                Part::External => self.external.alloc(layout),
            }
        })
    }

    /// Release a block to the heap that owns it.
    ///
    /// # Safety
    /// As for `GlobalAlloc::dealloc`, and `part` is the block's owner.
    unsafe fn dealloc_in(&self, part: Part, p: *mut u8, layout: Layout) {
        heap_operation(|| unsafe {
            match part {
                Part::Ordinary => self.ordinary.dealloc(p, layout),
                Part::Private => self.private.dealloc(p, layout),
                Part::External => self.external.dealloc(p, layout),
            }
        })
    }

    pub(crate) fn carved_lockfree(&self) -> usize {
        self.ordinary.carved_lockfree()
            + self.private.carved_lockfree()
            + self.external.carved_lockfree()
    }

    pub(crate) fn live_lockfree(&self) -> usize {
        self.ordinary.live_lockfree() + self.private.live_lockfree() + self.external.live_lockfree()
    }

    #[cfg(feature = "arena-trace")]
    pub(crate) fn free_list_bytes(&self) -> usize {
        heap_operation(|| self.ordinary.free_list_bytes())
            + heap_operation(|| self.private.free_list_bytes())
            + heap_operation(|| self.external.free_list_bytes())
    }
}

/// The heap a block belongs to, which its address decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Ordinary,
    Private,
    External,
}

// The regions never overlap. Each heap serializes its own operations.
// Scope changes cannot redirect a free or a resize.
unsafe impl GlobalAlloc for TlsHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let part = if in_serve_thread() && self.use_private.load(Relaxed) {
            Part::Private
        } else {
            Part::Ordinary
        };
        // Both heaps are internal. Forward the caller's nonempty layout.
        unsafe { self.alloc_in(part, layout) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        let part = self.owner(p);
        // GlobalAlloc supplies the same live allocation and layout.
        unsafe {
            if part != Part::Ordinary {
                for offset in 0..layout.size() {
                    ptr::write_volatile(p.add(offset), 0);
                }
            }
            self.dealloc_in(part, p, layout);
        }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let Ok(new) = Layout::from_size_align(size, layout.align()) else {
            return ptr::null_mut();
        };
        let part = self.owner(p);
        if part != Part::Ordinary && !in_serve_thread() {
            return ptr::null_mut();
        }
        // The old allocation stays live until the disjoint copy succeeds.
        unsafe {
            let dest = self.alloc_in(part, new);
            if !dest.is_null() {
                ptr::copy_nonoverlapping(p, dest, size.min(layout.size()));
                self.dealloc(p, layout);
            }
            dest
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    std::thread_local! {
        pub(super) static REGISTERS: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
    }

    #[repr(align(16))]
    struct Region([u8; 8192]);

    fn check_interruption(core: u32, ipsr: u32) {
        let mut internal = Region([0; 8192]);
        let mut external = Region([0; 8192]);
        let heap = TlsHeap::empty();
        let layout = Layout::array::<u8>(64).unwrap();
        // Both arrays are aligned, disjoint and live until the last free.
        unsafe {
            heap.init(internal.0.as_mut_ptr(), internal.0.len());
            assert!(heap.add_region(external.0.as_mut_ptr(), external.0.len()));
            let outer = heap.select(Area::Private);
            let nested = heap.select(Area::Private);
            assert_eq!(outer, Area::Default);
            assert_eq!(nested, Area::Private);
            let key = heap.alloc(layout);
            assert!(!key.is_null());
            let record = heap.allocate_buffer(layout.size()).unwrap().as_ptr();
            REGISTERS.set((core, ipsr));
            let unrelated = heap.alloc(layout);
            assert!(!unrelated.is_null());
            assert_eq!(heap.owner(unrelated), Part::Ordinary);
            let previous = heap.select(Area::Private);
            assert_eq!(previous, Area::Default);
            assert!(heap.allocate_buffer(layout.size()).is_none());
            assert!(heap.realloc(key, layout, 128).is_null());
            assert!(heap.realloc(record, layout, 128).is_null());
            let unrelated = heap.realloc(unrelated, layout, 128);
            assert!(!unrelated.is_null());
            assert_eq!(heap.owner(unrelated), Part::Ordinary);
            assert_eq!(heap.select(previous), Area::Default);
            heap.dealloc(unrelated, Layout::array::<u8>(128).unwrap());
            REGISTERS.set((0, 0));
            assert_eq!(heap.select(nested), Area::Private);
            let resumed = heap.alloc(layout);
            assert!(!resumed.is_null());
            assert_eq!(heap.owner(resumed), Part::Private);
            assert_eq!(heap.select(outer), Area::Private);
            heap.dealloc(resumed, layout);
            heap.dealloc(record, layout);
            heap.dealloc(key, layout);
            assert_eq!(heap.live_lockfree(), 0);
        }
    }

    // An aligned span of `len` bytes on the host's heap, freed when the test ends.
    fn span(len: usize) -> (Vec<u8>, *mut u8) {
        let mut bytes = vec![0u8; len + 16];
        let base = bytes.as_mut_ptr().wrapping_add(bytes.as_ptr().align_offset(16));
        (bytes, base)
    }

    #[test]
    fn a_board_without_psram_keeps_the_end_of_its_heap_for_one_session() {
        let len = 400 * 1024;
        let (_bytes, base) = span(len);
        let heap = TlsHeap::empty();
        let queue = SRAM_QUEUES.queue_bytes();
        // The span is aligned, exclusive and outlives every allocation below.
        unsafe {
            assert!(heap.init_without_psram(base, len));
            assert!(heap.ready());
            let program_end = base as usize + len - SRAM_PRIVATE - SRAM_RECORD_WINDOW;
            let private = program_end..program_end + SRAM_PRIVATE;
            let window = private.end..base as usize + len;
            assert_eq!(program_end % 16, 0);
            // The program's heap takes what the engine does not keep.
            let small = Layout::array::<u8>(512).unwrap();
            let program = heap.alloc(small);
            assert!((base as usize..program_end).contains(&(program as usize)));
            // The engine's allocations come from its own part, and never spill.
            assert_eq!(heap.select(Area::Private), Area::Default);
            let key = heap.alloc(small);
            assert!(private.contains(&(key as usize)));
            assert!(heap.alloc(Layout::array::<u8>(SRAM_PRIVATE).unwrap()).is_null());
            assert_eq!(heap.select(Area::Default), Area::Private);
            // One session's buffers and the copy of a chain as long as the client accepts fit
            // in the window; a second session's do not.
            let input = heap.allocate_buffer(queue).unwrap().as_ptr();
            let output = heap.allocate_buffer(4096 + 128).unwrap().as_ptr();
            let plain = heap.allocate_buffer(queue).unwrap().as_ptr();
            let leaf = heap.allocate_buffer(SRAM_QUEUES.handshake_message_bytes()).unwrap().as_ptr();
            for p in [input, output, plain, leaf] {
                assert!(window.contains(&(p as usize)));
            }
            assert!(heap.allocate_buffer(queue).is_none());
            let lengths = [SRAM_QUEUES.handshake_message_bytes(), queue, 4096 + 128, queue];
            for (p, n) in [leaf, plain, output, input].into_iter().zip(lengths) {
                heap.dealloc(p, Layout::array::<u8>(n).unwrap());
            }
            heap.dealloc(key, small);
            heap.dealloc(program, small);
            assert_eq!(heap.live_lockfree(), 0);
        }
    }

    // The engine's pattern: a few blocks that live for the whole run, sessions whose blocks of every
    // size come and go, then one server's long chain read whole, whose copy of `copy` bytes must
    // still find room: the engine cannot survive running out of its own heap.
    //
    // # Safety
    // `heap` is initialized over a live span, and nothing else uses its engine heap.
    unsafe fn sessions_then_a_long_copy(heap: &TlsHeap, copy: usize) {
        unsafe {
            assert_eq!(heap.select(Area::Private), Area::Default);
            let kept: Vec<(*mut u8, Layout)> = [176usize, 320]
                .iter()
                .map(|&n| {
                    let layout = Layout::array::<u8>(n).unwrap();
                    (heap.alloc(layout), layout)
                })
                .collect();
            let mut seed = 0x9e37_79b9u32;
            for session in 0..100 {
                let mut blocks = Vec::new();
                for _ in 0..40 {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let layout = Layout::array::<u8>(16 + (seed >> 8) as usize % 1500).unwrap();
                    let p = heap.alloc(layout);
                    assert!(!p.is_null(), "session {session} ran out of the engine's heap");
                    blocks.push((p, layout));
                }
                for (p, layout) in blocks.into_iter().rev() {
                    heap.dealloc(p, layout);
                }
            }
            let chain = Layout::array::<u8>(copy).unwrap();
            let p = heap.alloc(chain);
            assert!(!p.is_null(), "a chain's copy of {copy} B found no room after the sessions");
            heap.dealloc(p, chain);
            for (p, layout) in kept {
                heap.dealloc(p, layout);
            }
            assert_eq!(heap.select(Area::Default), Area::Private);
        }
    }

    #[test]
    fn a_board_without_psram_still_holds_a_long_chain_after_many_sessions() {
        let len = 400 * 1024;
        let (_bytes, base) = span(len);
        let heap = TlsHeap::empty();
        // The span is aligned, exclusive and outlives every allocation below.
        unsafe {
            assert!(heap.init_without_psram(base, len));
            sessions_then_a_long_copy(&heap, SRAM_PRIVATE * 3 / 4);
        }
    }

    #[test]
    fn a_board_with_psram_still_holds_a_long_chain_after_many_sessions() {
        let len = 360 * 1024;
        let (_bytes, base) = span(len);
        let heap = TlsHeap::empty();
        // The span is aligned, exclusive and outlives every allocation below.
        unsafe {
            heap.init(base, len);
            sessions_then_a_long_copy(&heap, len / 2 * 3 / 4);
        }
    }

    #[test]
    fn a_heap_too_small_to_keep_room_for_the_engine_goes_to_the_program_alone() {
        let len = (SRAM_PRIVATE + SRAM_RECORD_WINDOW) & !15;
        let (_bytes, base) = span(len);
        let heap = TlsHeap::empty();
        // The span is aligned, exclusive and outlives every allocation below.
        unsafe {
            assert!(!heap.init_without_psram(base, len));
            assert!(!heap.ready());
            assert!(heap.allocate_buffer(64).is_none());
            let block = Layout::array::<u8>(len / 2).unwrap();
            let program = heap.alloc(block);
            assert!(!program.is_null());
            heap.dealloc(program, block);
        }
    }

    #[test]
    fn the_exchange_stack_is_lent_to_one_exchange_at_a_time() {
        let mut lent = 0;
        for _ in 0..2 {
            lend_exchange_stack(&mut |stack| {
                assert!(stack.len() == EXCHANGE_STACK);
                assert_eq!(stack.as_ptr() as usize % 16, 0);
                lent += 1;
                lend_exchange_stack(&mut |_| panic!("lent twice"));
            });
        }
        assert_eq!(lent, 2);
    }

    #[test]
    fn interrupt_cannot_inherit_or_replace_the_tls_selection() {
        check_interruption(0, 37);
    }

    #[test]
    fn other_core_cannot_inherit_or_replace_the_tls_selection() {
        check_interruption(1, 0);
        check_interruption(1, 37);
    }

    #[test]
    fn foreign_select_and_restore_leave_the_serving_thread_unchanged() {
        let heap = TlsHeap::empty();
        assert_eq!(heap.select(Area::Private), Area::Default);
        for context in [(0, 37), (1, 0), (1, 37)] {
            REGISTERS.set(context);
            assert_eq!(heap.select(Area::Default), Area::Default);
            assert_eq!(heap.select(Area::Private), Area::Default);
            assert_eq!(heap.select(Area::Default), Area::Default);
            REGISTERS.set((0, 0));
            assert_eq!(heap.select(Area::Private), Area::Private);
        }
        assert_eq!(heap.select(Area::Default), Area::Private);
    }

    #[test]
    fn program_allocations_spill_into_psram_but_never_into_the_record_buffers() {
        #[repr(align(16))]
        struct Wide([u8; 65536]);
        let mut internal = Region([0; 8192]);
        let mut external = Wide([0; 65536]);
        let heap = TlsHeap::empty();
        let small = Layout::array::<u8>(512).unwrap();
        let large = Layout::array::<u8>(6144).unwrap();
        // Both arrays are aligned, disjoint and live for the whole test.
        unsafe {
            heap.init(internal.0.as_mut_ptr(), internal.0.len());
            assert!(heap.add_region(external.0.as_mut_ptr(), external.0.len()));
            let sram = internal.0.as_ptr_range();
            let psram = external.0.as_ptr_range();
            // A program block too large for the program's part of SRAM comes from the PSRAM, and
            // never from the part kept for the engine's record buffers.
            let spilled = heap.alloc(large);
            assert!(psram.contains(&spilled.cast_const()));
            assert_eq!(heap.owner(spilled), Part::Ordinary);
            let record = heap.allocate_buffer(small.size()).unwrap().as_ptr();
            assert!(psram.contains(&record.cast_const()));
            assert_eq!(heap.owner(record), Part::External);
            // A program block in SRAM can grow into the PSRAM too.
            let program = heap.alloc(small);
            assert!(sram.contains(&program.cast_const()));
            let grown = heap.realloc(program, small, large.size());
            assert!(psram.contains(&grown.cast_const()));
            assert_eq!(heap.owner(grown), Part::Ordinary);
            // An allocation in the engine's scope never leaves SRAM.
            assert_eq!(heap.select(Area::Private), Area::Default);
            let key = heap.alloc(small);
            assert!(sram.contains(&key.cast_const()));
            assert!(heap.alloc(large).is_null());
            assert_eq!(heap.select(Area::Default), Area::Private);
            heap.dealloc(key, small);
            heap.dealloc(grown, large);
            heap.dealloc(record, small);
            heap.dealloc(spilled, large);
            assert_eq!(heap.live_lockfree(), 0);
        }
    }

    #[test]
    fn tls_allocations_do_not_spill_and_frees_follow_the_address() {
        let mut internal = Region([0; 8192]);
        let mut external = Region([0; 8192]);
        let sram = &mut internal.0;
        let psram = &mut external.0;
        let heap = TlsHeap::empty();
        let small = Layout::from_size_align(512, 8).unwrap();
        let large = Layout::from_size_align(6144, 8).unwrap();
        // The arrays are disjoint, outlive the heap and have no other users.
        unsafe {
            heap.init(sram.as_mut_ptr(), sram.len() - 16);
            let boot = heap.alloc(small);
            assert!(sram.as_ptr_range().contains(&boot.cast_const()));
            let octets = Layout::array::<u8>(512).unwrap();
            assert!(heap.allocate_buffer(octets.size()).is_none());
            assert!(heap.add_region(psram.as_mut_ptr(), psram.len()));
            assert_eq!(heap.select(Area::Private), Area::Default);
            assert!(heap.allocate_buffer(0).is_none());
            assert!(heap.allocate_buffer(usize::MAX).is_none());
            assert!(heap.allocate_buffer(psram.len() + 1).is_none());
            let record = heap.allocate_buffer(octets.size()).unwrap().as_ptr();
            assert!(psram.as_ptr_range().contains(&record.cast_const()));
            let der = heap.alloc(octets);
            let state = heap.alloc(small);
            assert!(sram.as_ptr_range().contains(&der.cast_const()));
            assert!(sram.as_ptr_range().contains(&state.cast_const()));
            assert_eq!(heap.owner(der), Part::Private);
            heap.dealloc(state, small);
            let key = heap.alloc(small);
            assert!(sram.as_ptr_range().contains(&key.cast_const()));
            assert_eq!(key as usize % 16, 0);
            assert!(heap.alloc(large).is_null());
            heap.dealloc(boot, small);
            assert_eq!(heap.select(Area::Default), Area::Private);
            let larger = Layout::array::<u8>(1024).unwrap();
            let der = heap.realloc(der, octets, larger.size());
            assert!(sram.as_ptr_range().contains(&der.cast_const()));
            assert_eq!(heap.owner(der), Part::Private);
            heap.dealloc(der, larger);
            let record = heap.realloc(record, octets, larger.size());
            assert!(psram.as_ptr_range().contains(&record.cast_const()));
            heap.dealloc(record, larger);
            assert!(heap.realloc(key, small, large.size()).is_null());
            heap.dealloc(key, small);
            assert_eq!(heap.live_lockfree(), 0);
            assert!(heap.carved_lockfree() > 0);
            #[cfg(feature = "arena-trace")]
            assert!(heap.free_list_bytes() > 0);
        }
    }
}
