//! The interpreter's heaps on a board with the rustls client, and the stack
//! of that client's post-quantum key exchange.
//!
//! Only the interpreter thread on core zero can use the private heap
//! selector. An interrupt or the other core sees the ordinary heap and
//! cannot change the selection, even on restoration of a nested scope.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering, Ordering::Relaxed};
use lamella_heap::LockedHeap;
use lamella_tls_rustls::Area;

/// The PSRAM kept for the TLS engine's record buffers and certificate
/// copies, at its start. The program's heap takes the rest.
const RECORD_WINDOW: usize = 1024 * 1024;

/// The stack that the post-quantum key exchange runs on. The firmware's own
/// stack has no room for it beside the interpreter. It holds secrets while an
/// exchange runs, so it is in SRAM and serves nothing else.
const EXCHANGE_STACK: usize = 96 * 1024;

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
    private: LockedHeap,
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
            private: LockedHeap::empty(),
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

    /// Hand over the board's PSRAM. Its start holds the engine's record
    /// buffers and certificate copies, and the program's heap takes the rest,
    /// for blocks that do not fit in the program's part of SRAM.
    ///
    /// # Safety
    /// The window must meet the requirements of LockedHeap::init and
    /// be disjoint from internal RAM.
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

    fn owner(&self, p: *mut u8) -> &LockedHeap {
        let addr = p as usize;
        if (self.private_base.load(Relaxed)..self.private_end.load(Relaxed)).contains(&addr) {
            &self.private
        } else if (self.external_base.load(Relaxed)..self.external_end.load(Relaxed))
            .contains(&addr)
        {
            &self.external
        } else {
            &self.ordinary
        }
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

// The regions never overlap. Each LockedHeap serializes its own
// operations. Scope changes cannot redirect a free or a resize.
unsafe impl GlobalAlloc for TlsHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let heap = if in_serve_thread() && self.use_private.load(Relaxed) {
            &self.private
        } else {
            &self.ordinary
        };
        // Both heaps are internal. Forward the caller's nonempty layout.
        heap_operation(|| unsafe { heap.alloc(layout) })
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        let heap = self.owner(p);
        // GlobalAlloc supplies the same live allocation and layout.
        unsafe {
            if !ptr::eq(heap, &self.ordinary) {
                for offset in 0..layout.size() {
                    ptr::write_volatile(p.add(offset), 0);
                }
            }
            heap_operation(|| heap.dealloc(p, layout));
        }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let Ok(new) = Layout::from_size_align(size, layout.align()) else {
            return ptr::null_mut();
        };
        let heap = self.owner(p);
        if !ptr::eq(heap, &self.ordinary) && !in_serve_thread() {
            return ptr::null_mut();
        }
        // The old allocation stays live until the disjoint copy succeeds.
        unsafe {
            let dest = heap_operation(|| heap.alloc(new));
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
            assert!(ptr::eq(heap.owner(unrelated), &heap.ordinary));
            let previous = heap.select(Area::Private);
            assert_eq!(previous, Area::Default);
            assert!(heap.allocate_buffer(layout.size()).is_none());
            assert!(heap.realloc(key, layout, 128).is_null());
            assert!(heap.realloc(record, layout, 128).is_null());
            let unrelated = heap.realloc(unrelated, layout, 128);
            assert!(!unrelated.is_null());
            assert!(ptr::eq(heap.owner(unrelated), &heap.ordinary));
            assert_eq!(heap.select(previous), Area::Default);
            heap.dealloc(unrelated, Layout::array::<u8>(128).unwrap());
            REGISTERS.set((0, 0));
            assert_eq!(heap.select(nested), Area::Private);
            let resumed = heap.alloc(layout);
            assert!(!resumed.is_null());
            assert!(ptr::eq(heap.owner(resumed), &heap.private));
            assert_eq!(heap.select(outer), Area::Private);
            heap.dealloc(resumed, layout);
            heap.dealloc(record, layout);
            heap.dealloc(key, layout);
            assert_eq!(heap.live_lockfree(), 0);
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
            assert!(ptr::eq(heap.owner(spilled), &heap.ordinary));
            let record = heap.allocate_buffer(small.size()).unwrap().as_ptr();
            assert!(psram.contains(&record.cast_const()));
            assert!(ptr::eq(heap.owner(record), &heap.external));
            // A program block in SRAM can grow into the PSRAM too.
            let program = heap.alloc(small);
            assert!(sram.contains(&program.cast_const()));
            let grown = heap.realloc(program, small, large.size());
            assert!(psram.contains(&grown.cast_const()));
            assert!(ptr::eq(heap.owner(grown), &heap.ordinary));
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
            assert!(ptr::eq(heap.owner(der), &heap.private));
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
            assert!(ptr::eq(heap.owner(der), &heap.private));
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
