//! A first-fit heap that merges freed neighbours, for a region that must still hand out one large
//! block after many small ones have come and gone. The segregated-fit heap beside it cannot promise
//! that, because a freed block keeps its size class there and never joins its neighbours.
//!
//! Free blocks are kept in address order. A request takes the first free block that holds it, and
//! what is left of that block stays free. A freed block joins the free block before it and the one
//! after it when they touch, so a region whose blocks have all come back is one free block again.
//! Finding a block walks the free list, which stays short because freed neighbours merge.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr;
#[cfg(target_has_atomic = "8")]
use core::sync::atomic::AtomicBool;
use core::sync::atomic::{AtomicUsize, Ordering};

/// The block granularity, the size of a block's header, and the least alignment of a payload.
const UNIT: usize = 16;

/// A free block's header, at the block's start.
#[repr(C)]
struct Free {
    /// The whole block, header included, in bytes.
    size: usize,
    /// The next free block by address, or null.
    next: *mut Free,
}

/// The free list and its counts, changed only under the heap's lock.
struct Region {
    head: *mut Free,
    live: usize,
    peak: usize,
}

impl Region {
    /// Takes `need` bytes, header included, for a payload aligned to `align`, from the first free
    /// block that holds them. Null when none does.
    ///
    /// # Safety
    /// The free list must be well formed: blocks inside the region, aligned to [`UNIT`], their
    /// sizes multiples of it, in address order and apart.
    unsafe fn take(&mut self, need: usize, align: usize) -> *mut u8 {
        let mut link: *mut *mut Free = &mut self.head;
        loop {
            let block = unsafe { *link };
            if block.is_null() {
                return ptr::null_mut();
            }
            let start = block as usize;
            let (size, next) = unsafe { ((*block).size, (*block).next) };
            let end = start + size;
            // The header sits just below the payload. A stricter alignment leaves a gap below the
            // header, a whole number of units because every address and alignment here is one.
            let Some(payload) = start.checked_add(UNIT + align - 1).map(|a| a & !(align - 1)) else {
                return ptr::null_mut();
            };
            let header = payload - UNIT;
            if let Some(stop) = header.checked_add(need)
                && stop <= end
            {
                let mut rest = next;
                if stop < end {
                    let tail = stop as *mut Free;
                    unsafe { tail.write(Free { size: end - stop, next: rest }) };
                    rest = tail;
                }
                if header > start {
                    unsafe { block.write(Free { size: header - start, next: rest }) };
                    rest = block;
                }
                unsafe { *link = rest };
                unsafe { (header as *mut usize).write(need) };
                self.live += need;
                self.peak = self.peak.max(self.live);
                return payload as *mut u8;
            }
            link = unsafe { &raw mut (*block).next };
        }
    }

    /// Returns the block whose payload is at `payload`, merging it with the free blocks it touches.
    ///
    /// # Safety
    /// `payload` must be a payload [`Region::take`] handed out and not yet returned.
    unsafe fn give(&mut self, payload: *mut u8) {
        let header = payload as usize - UNIT;
        let size = unsafe { (header as *const usize).read() };
        self.live -= size;
        let mut prev: *mut Free = ptr::null_mut();
        let mut next = self.head;
        while !next.is_null() && (next as usize) < header {
            prev = next;
            next = unsafe { (*next).next };
        }
        let block = header as *mut Free;
        unsafe { block.write(Free { size, next }) };
        if !next.is_null() && header + size == next as usize {
            unsafe {
                (*block).size += (*next).size;
                (*block).next = (*next).next;
            }
        }
        if prev.is_null() {
            self.head = block;
        } else if prev as usize + unsafe { (*prev).size } == header {
            unsafe {
                (*prev).size += (*block).size;
                (*prev).next = (*block).next;
            }
        } else {
            unsafe { (*prev).next = block };
        }
    }

    /// The bytes on the free list, and the largest free block.
    fn free(&self) -> (usize, usize) {
        let (mut total, mut largest) = (0, 0);
        let mut block = self.head;
        while !block.is_null() {
            let (size, next) = unsafe { ((*block).size, (*block).next) };
            total += size;
            largest = largest.max(size);
            block = next;
        }
        (total, largest)
    }
}

/// A first-fit heap over one region that merges freed neighbours (see the module's comment).
pub struct FirstFitHeap {
    #[cfg(target_has_atomic = "8")]
    locked: AtomicBool,
    region: UnsafeCell<Region>,
    /// Bytes handed out and not returned, headers included, mirrored for reading without the lock.
    live: AtomicUsize,
    /// The most bytes handed out at once since [`FirstFitHeap::init`], mirrored the same way.
    peak: AtomicUsize,
}

impl FirstFitHeap {
    /// An empty heap; call [`FirstFitHeap::init`] with its region before the first allocation.
    #[must_use]
    pub const fn empty() -> FirstFitHeap {
        FirstFitHeap {
            #[cfg(target_has_atomic = "8")]
            locked: AtomicBool::new(false),
            region: UnsafeCell::new(Region { head: ptr::null_mut(), live: 0, peak: 0 }),
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }

    /// Points the heap at the `size` bytes at `base`, all of them free, and forgets every block it
    /// handed out before.
    ///
    /// # Safety
    /// The region must be writable, used by nothing else, and outlive every block the heap hands
    /// out; no block of an earlier region may be given back after this call.
    pub unsafe fn init(&self, base: *mut u8, size: usize) {
        let start = (base as usize).saturating_add(UNIT - 1) & !(UNIT - 1);
        let end = (base as usize).saturating_add(size) & !(UNIT - 1);
        self.with(|region| {
            region.head = if end >= start + UNIT {
                let block = start as *mut Free;
                unsafe { block.write(Free { size: end - start, next: ptr::null_mut() }) };
                block
            } else {
                ptr::null_mut()
            };
            region.live = 0;
            region.peak = 0;
        });
        self.live.store(0, Ordering::Relaxed);
        self.peak.store(0, Ordering::Relaxed);
    }

    #[cfg(target_has_atomic = "8")]
    fn with<T>(&self, body: impl FnOnce(&mut Region) -> T) -> T {
        while self.locked.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        let result = body(unsafe { &mut *self.region.get() });
        self.locked.store(false, Ordering::Release);
        result
    }

    #[cfg(not(target_has_atomic = "8"))]
    fn with<T>(&self, body: impl FnOnce(&mut Region) -> T) -> T {
        crate::critical_section(|| body(unsafe { &mut *self.region.get() }))
    }

    /// Bytes handed out and not returned, headers included, read without the lock.
    #[must_use]
    pub fn live_lockfree(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// The most bytes handed out at once since [`FirstFitHeap::init`], read without the lock. It
    /// answers what a segregated-fit heap's carved figure answers: how much of the region a run
    /// needed.
    #[must_use]
    pub fn carved_lockfree(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    /// Bytes on the free list (takes the lock).
    #[must_use]
    pub fn free_list_bytes(&self) -> usize {
        self.with(|region| region.free().0)
    }

    /// The largest block a request can take now, header included (takes the lock).
    #[must_use]
    pub fn largest_free_block(&self) -> usize {
        self.with(|region| region.free().1)
    }
}

unsafe impl Sync for FirstFitHeap {}

unsafe impl GlobalAlloc for FirstFitHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(UNIT);
        let Some(need) = layout.size().max(1).checked_add(2 * UNIT - 1).map(|n| n & !(UNIT - 1)) else {
            return ptr::null_mut();
        };
        let (block, live, peak) = self.with(|region| (unsafe { region.take(need, align) }, region.live, region.peak));
        self.live.store(live, Ordering::Relaxed);
        self.peak.store(peak, Ordering::Relaxed);
        block
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        if ptr.is_null() {
            return;
        }
        let live = self.with(|region| {
            unsafe { region.give(ptr) };
            region.live
        });
        self.live.store(live, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    #[repr(align(256))]
    struct Area<const N: usize>([u8; N]);

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 8).unwrap()
    }

    #[test]
    fn blocks_freed_in_any_order_merge_back_into_one_free_block() {
        let mut area = std::boxed::Box::new(Area([0u8; 64 * 1024]));
        let heap = FirstFitHeap::empty();
        // Safety: the area is aligned, used by nothing else, and outlives every block below.
        unsafe { heap.init(area.0.as_mut_ptr(), area.0.len()) };
        let whole = heap.largest_free_block();
        assert_eq!(whole, 64 * 1024);
        let sizes = [48usize, 1100, 200, 13_904, 520, 3000, 16, 7000, 96, 2048];
        let mut taken: Vec<(*mut u8, usize)> = Vec::new();
        for &size in &sizes {
            // Safety: a nonzero layout.
            let block = unsafe { heap.alloc(layout(size)) };
            assert!(!block.is_null());
            assert_eq!(block as usize % UNIT, 0);
            taken.push((block, size));
        }
        assert!(heap.live_lockfree() > sizes.iter().sum::<usize>());
        for i in [3usize, 0, 7, 1, 9, 5, 2, 8, 4, 6] {
            let (block, size) = taken[i];
            // Safety: each block is given back once, with its layout.
            unsafe { heap.dealloc(block, layout(size)) };
        }
        assert_eq!(heap.live_lockfree(), 0);
        assert_eq!(heap.free_list_bytes(), whole);
        assert_eq!(heap.largest_free_block(), whole);
    }

    // The engine's pattern: a few small blocks that live for the whole run, taken first, then
    // sessions whose many blocks of every size come and go in any order, then one block of all the
    // rest of the region.
    #[test]
    fn a_large_block_fits_after_many_sessions_of_small_ones() {
        let mut area = std::boxed::Box::new(Area([0u8; 72 * 1024]));
        let heap = FirstFitHeap::empty();
        // Safety: the area is aligned, used by nothing else, and outlives every block below.
        unsafe { heap.init(area.0.as_mut_ptr(), area.0.len()) };
        let kept: Vec<(*mut u8, usize)> = [176usize, 96, 320, 48]
            .iter()
            // Safety: nonzero layouts.
            .map(|&size| (unsafe { heap.alloc(layout(size)) }, size))
            .collect();
        assert!(kept.iter().all(|(block, _)| !block.is_null()));
        let held = heap.live_lockfree();
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed >> 8
        };
        for session in 0..200 {
            let mut blocks = Vec::new();
            for _ in 0..30 {
                let size = 16 + next() as usize % 2000;
                // Safety: a nonzero layout.
                let block = unsafe { heap.alloc(layout(size)) };
                assert!(!block.is_null(), "session {session} ran out with {} live", heap.live_lockfree());
                blocks.push((block, size));
            }
            while !blocks.is_empty() {
                let (block, size) = blocks.swap_remove(next() as usize % blocks.len());
                // Safety: each block is given back once, with its layout.
                unsafe { heap.dealloc(block, layout(size)) };
            }
            assert_eq!(heap.live_lockfree(), held);
            assert_eq!(heap.largest_free_block(), 72 * 1024 - held);
        }
        let large = 72 * 1024 - held - UNIT;
        // Safety: a nonzero layout.
        let block = unsafe { heap.alloc(layout(large)) };
        assert!(!block.is_null(), "{large} B did not fit beside {held} B kept");
        // Safety: the blocks are given back once, with their layouts.
        unsafe {
            heap.dealloc(block, layout(large));
            for (block, size) in kept {
                heap.dealloc(block, layout(size));
            }
        }
        assert_eq!(heap.largest_free_block(), 72 * 1024);
    }

    #[test]
    fn a_stricter_alignment_is_honoured_and_the_gap_below_it_stays_free() {
        let mut area = std::boxed::Box::new(Area([0u8; 8192]));
        let heap = FirstFitHeap::empty();
        // Safety: the area is aligned, used by nothing else, and outlives every block below.
        unsafe { heap.init(area.0.as_mut_ptr(), area.0.len()) };
        // Safety: nonzero layouts; each block is given back once, with its layout.
        unsafe {
            let small = heap.alloc(layout(16));
            let wide = Layout::from_size_align(256, 256).unwrap();
            let aligned = heap.alloc(wide);
            assert!(!aligned.is_null());
            assert_eq!(aligned as usize % 256, 0);
            // The area starts on a 256-byte boundary, so the aligned payload is one boundary up and
            // the gap between the two blocks serves a later small request.
            let filler = heap.alloc(layout(16));
            assert!((filler as usize) < aligned as usize);
            heap.dealloc(filler, layout(16));
            heap.dealloc(aligned, wide);
            heap.dealloc(small, layout(16));
        }
        assert_eq!(heap.largest_free_block(), 8192);
    }

    #[test]
    fn a_request_no_free_block_holds_is_refused_and_counted_nowhere() {
        let mut area = std::boxed::Box::new(Area([0u8; 4096]));
        let heap = FirstFitHeap::empty();
        // Safety: the area is aligned, used by nothing else, and outlives every block below.
        unsafe { heap.init(area.0.as_mut_ptr(), area.0.len()) };
        // Safety: nonzero layouts; the one block taken is given back with its layout.
        unsafe {
            assert!(heap.alloc(layout(4096)).is_null());
            assert!(heap.alloc(Layout::from_size_align(isize::MAX as usize - 64, 8).unwrap()).is_null());
            let most = heap.alloc(layout(4096 - UNIT));
            assert!(!most.is_null());
            assert_eq!(heap.live_lockfree(), 4096);
            assert_eq!(heap.carved_lockfree(), 4096);
            assert!(heap.alloc(layout(1)).is_null());
            heap.dealloc(most, layout(4096 - UNIT));
        }
        assert_eq!(heap.live_lockfree(), 0);
        assert_eq!(heap.carved_lockfree(), 4096);
        assert_eq!(heap.free_list_bytes(), 4096);
    }
}
