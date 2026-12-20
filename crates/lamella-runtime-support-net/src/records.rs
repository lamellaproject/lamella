//! The memory of a TLS session's records: what has arrived from the peer, what the program has not read yet, and the copies
//! of certificates. A session takes 172 KB of it, which an RP2350's own RAM does not have to spare, so a board with a PSRAM
//! keeps them there. The engine's keys and the rest of its state never go there: they are allocated in the region of the
//! network, in the chip.

use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;

use lamella_heap::LockedHeap;

/// A window of memory outside the network's region, and the heap over it.
pub(crate) struct Records {
    heap: LockedHeap,
    start: usize,
    end: usize,
}

impl Records {
    /// The records' memory in the `length` bytes at `base`.
    ///
    /// # Safety
    /// The bytes must be writable and used by nothing else for as long as a block of them can be alive, and `base` must be
    /// aligned to 16 bytes.
    pub(crate) unsafe fn new(base: *mut u8, length: usize) -> Self {
        let heap = LockedHeap::empty();
        unsafe { heap.init(base, length) };
        Records { heap, start: base as usize, end: base as usize + length }
    }

    /// An empty vector with room for `capacity` bytes of this memory, or `None` when there is none left.
    pub(crate) fn vector(&self, capacity: usize) -> Option<Vec<u8>> {
        let layout = Layout::array::<u8>(capacity).ok().filter(|layout| layout.size() != 0)?;
        let block = NonNull::new(unsafe { self.heap.alloc(layout) })?;
        Some(unsafe { Vec::from_raw_parts(block.as_ptr(), 0, capacity) })
    }

    /// A block of this memory, or null when there is none left.
    #[cfg(feature = "tls-test-server")]
    pub(crate) fn allocate(&self, layout: Layout) -> *mut u8 {
        unsafe { self.heap.alloc(layout) }
    }

    /// Whether `block` lies in this memory.
    pub(crate) fn owns(&self, block: *const u8) -> bool {
        (self.start..self.end).contains(&(block as usize))
    }

    /// Takes a block back that [`vector`](Self::vector) handed out.
    ///
    /// # Safety
    /// `block` must be such a block, with this `layout`, and not taken back yet.
    pub(crate) unsafe fn take_back(&self, block: *mut u8, layout: Layout) {
        unsafe { self.heap.dealloc(block, layout) };
    }
}

/// Writes zeros over a block before its memory is used for something else. A TLS session leaves what it decrypted in its
/// blocks, and some of its keys.
///
/// # Safety
/// The `length` bytes at `block` must be writable and no longer in use.
pub(crate) unsafe fn wipe(block: *mut u8, length: usize) {
    for at in 0..length {
        unsafe { block.add(at).write_volatile(0) };
    }
}
