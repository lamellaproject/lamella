//! The heap of the RP2350's bundle images, Python's and JavaScript's: the reclaiming allocator over
//! the RAM the board gives it, the size of a request it could not satisfy, and the bytes in use that
//! a runtime's probe reads at its safe points.
//!
//! An image may divide the heap in two. The serve tier's region holds what the serve tier keeps from
//! boot on. A run's region is what the engine allocates from while a program runs, and it is made
//! whole again when the run is over and nothing in it is live. The allocator never merges its size
//! classes, so without that a program that filled one class would leave the next program a heap with
//! its free bytes in that class; with it, every run starts from the heap the first run had.

use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The serve tier's region of a serving image's heap, at the heap's base, the same in both images:
/// what the serve tier keeps from boot on -- the USB device and class, and the frame reader's buffer,
/// which grows to the largest frame it has read -- and what it allocates as it works: a deploy's
/// chunk as it arrives and as it is staged for the flash, and the frames it sends. The rest of the
/// heap is the runs' region.
pub(crate) const SERVE_REGION_BYTES: usize = 64 * 1024;

/// The runs' region of the serving Python image's arena: what a Python program has, after the serve
/// tier's region.
#[cfg_attr(not(feature = "python"), allow(dead_code))]
pub(crate) const PYTHON_RUNS_REGION_BYTES: usize = 256 * 1024;

/// The board's heap: [`lamella_heap::LockedHeap`] regions, recording the size of a request they
/// cannot satisfy.
pub(crate) struct BoardHeap {
    serve: lamella_heap::LockedHeap,
    run: lamella_heap::LockedHeap,
    run_base: AtomicUsize,
    run_len: AtomicUsize,
    serve_len: AtomicUsize,
    in_run: AtomicBool,
    failed: AtomicUsize,
}

impl BoardHeap {
    /// A heap with no region yet; [`BoardHeap::init`] gives it one.
    pub(crate) const fn empty() -> Self {
        Self {
            serve: lamella_heap::LockedHeap::empty(),
            run: lamella_heap::LockedHeap::empty(),
            run_base: AtomicUsize::new(0),
            run_len: AtomicUsize::new(0),
            serve_len: AtomicUsize::new(0),
            in_run: AtomicBool::new(false),
            failed: AtomicUsize::new(0),
        }
    }

    /// Gives the heap its region: `size` bytes at `base`. Without a run's region it is the whole
    /// heap.
    ///
    /// # Safety
    /// As [`lamella_heap::LockedHeap::init`]: the region is writable, aligned to the heap's block,
    /// used by nothing else, and outlives every block the heap hands out.
    pub(crate) unsafe fn init(&self, base: *mut u8, size: usize) {
        unsafe { self.serve.init(base, size) };
        self.serve_len.store(size, Ordering::Relaxed);
    }

    /// Gives runs a region of their own: `size` bytes at `base`, which requests reach only between
    /// [`BoardHeap::begin_run`] and [`BoardHeap::end_run`].
    ///
    /// # Safety
    /// As [`BoardHeap::init`], and the region is apart from the one `init` was given.
    pub(crate) unsafe fn init_run_region(&self, base: *mut u8, size: usize) {
        unsafe { self.run.init(base, size) };
        self.run_base.store(base as usize, Ordering::Relaxed);
        self.run_len.store(size, Ordering::Relaxed);
    }

    /// Sends requests to the run's region, when the heap has one, until [`BoardHeap::end_run`].
    pub(crate) fn begin_run(&self) {
        if self.run_len.load(Ordering::Relaxed) != 0 {
            self.in_run.store(true, Ordering::Relaxed);
        }
    }

    /// Ends a run: requests go to the serve tier's region again, and the run's region is made whole
    /// when nothing in it is live. False when a block in it is still live; the region is then left
    /// as it is, and the image has to start the next run some other way.
    pub(crate) fn end_run(&self) -> bool {
        self.in_run.store(false, Ordering::Relaxed);
        let len = self.run_len.load(Ordering::Relaxed);
        if len == 0 {
            return true;
        }
        if self.run.live_lockfree() != 0 {
            return false;
        }
        // SAFETY: the region is the one `init_run_region` was given, and no block of it is live.
        unsafe { self.run.init(self.run_base.load(Ordering::Relaxed) as *mut u8, len) };
        true
    }

    /// Sends requests to the serve tier's region, for what the serve tier allocates while the engine
    /// calls into it, and answers the routing [`BoardHeap::resume`] restores afterwards.
    pub(crate) fn to_serve(&self) -> bool {
        self.in_run.swap(false, Ordering::Relaxed)
    }

    /// Restores the routing [`BoardHeap::to_serve`] answered.
    pub(crate) fn resume(&self, in_run: bool) {
        self.in_run.store(in_run, Ordering::Relaxed);
    }

    /// The bytes in use now, in the allocator's whole blocks: a request is rounded up to its size
    /// class, and the rest of its block serves no later request either. A count of the sizes
    /// requested leaves that rounding out, and answers free bytes the heap does not have. Lock-free
    /// and constant time, as a runtime's safe point needs.
    pub(crate) fn in_use(&self) -> usize {
        self.serve.live_lockfree() + self.run.live_lockfree()
    }

    /// What a run's engine reads at its safe points: the bytes in use in the run's region, in whole
    /// blocks, and the region's size; the whole heap's when it has no run's region.
    pub(crate) fn run_probe(&self, heap_bytes: usize) -> (usize, usize) {
        match self.run_len.load(Ordering::Relaxed) {
            0 => (self.in_use(), heap_bytes),
            len => (self.run.live_lockfree(), len),
        }
    }

    /// The bytes ever carved from the regions: the high-water, which falls only when a run's region
    /// is made whole. Lock-free, so a panic handler can read it.
    pub(crate) fn carved(&self) -> usize {
        self.serve.carved_lockfree() + self.run.carved_lockfree()
    }

    /// The serve tier's region: the bytes ever carved from it, which is the most it has needed, and
    /// its size. The figure an image's region is sized by.
    pub(crate) fn serve_high_water(&self) -> (usize, usize) {
        (self.serve.carved_lockfree(), self.serve_len.load(Ordering::Relaxed))
    }

    /// The size of the last request the heap could not satisfy, or 0 when none failed.
    pub(crate) fn failed_request(&self) -> usize {
        self.failed.load(Ordering::Relaxed)
    }

    /// Whether `pointer` lies in the run's region.
    fn in_run_region(&self, pointer: *mut u8) -> bool {
        let base = self.run_base.load(Ordering::Relaxed);
        let len = self.run_len.load(Ordering::Relaxed);
        (pointer as usize).wrapping_sub(base) < len
    }
}

unsafe impl GlobalAlloc for BoardHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = if self.in_run.load(Ordering::Relaxed) {
            unsafe { self.run.alloc(layout) }
        } else {
            let serve = unsafe { self.serve.alloc(layout) };
            if serve.is_null() && self.run_len.load(Ordering::Relaxed) != 0 {
                unsafe { self.run.alloc(layout) }
            } else {
                serve
            }
        };
        if pointer.is_null() {
            self.failed.store(layout.size(), Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        if self.in_run_region(pointer) {
            unsafe { self.run.dealloc(pointer, layout) }
        } else {
            unsafe { self.serve.dealloc(pointer, layout) }
        }
    }
}
