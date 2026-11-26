//! Raw local memory for method invocations on a single core.

use core::cell::UnsafeCell;
use core::ptr;

/// Each bit in the allocation map covers eight bytes. Each live block starts with two
/// words giving the previous block in its invocation and the length including the header.
#[repr(C, align(8))]
struct LocalMemory<const WORDS: usize> {
    storage: UnsafeCell<[[u64; 32]; WORDS]>,
    occupied: UnsafeCell<[u32; WORDS]>,
}

// The unsafe allocation and release operations require serialized access.
unsafe impl<const WORDS: usize> Sync for LocalMemory<WORDS> {}

impl<const WORDS: usize> LocalMemory<WORDS> {
    /// Creates an empty pool. Each map word covers 256 bytes of storage.
    pub const fn new() -> Self {
        assert!(WORDS <= u32::MAX as usize / 32);
        Self {
            storage: UnsafeCell::new([[0; 32]; WORDS]),
            occupied: UnsafeCell::new([0; WORDS]),
        }
    }

    /// Returns a fresh zeroed block, a null pointer for zero bytes, or `None` on exhaustion.
    ///
    /// # Safety
    /// Keep the pool at a fixed address while any block is live. Serialize calls on this pool.
    /// Each invocation owns a separate head initialized to zero and updated only by this pool.
    pub unsafe fn allocate(&self, head: &mut u32, bytes: usize) -> Option<*mut u8> {
        with_local_memory(|| {
            if bytes == 0 {
                return Some(ptr::null_mut());
            }
            let units = bytes.div_ceil(8) + 1;
            if units > WORDS * 32 {
                return None;
            }
            let map = unsafe { &mut *self.occupied.get() };
            let mut free = 0;
            for end in 0..WORDS * 32 {
                if map[end / 32] & (1 << (end % 32)) != 0 {
                    free = 0;
                    continue;
                }
                free += 1;
                if free == units {
                    let start = end + 1 - units;
                    for i in start..=end {
                        map[i / 32] |= 1 << (i % 32);
                    }
                    // Only these free units are written. Pointers into other blocks stay live.
                    let header = unsafe { self.storage.get().cast::<u64>().add(start).cast::<u32>() };
                    let payload = unsafe { header.add(2).cast::<u8>() };
                    unsafe {
                        header.write(*head);
                        header.add(1).write(units as u32);
                        payload.write_bytes(0, bytes);
                    }
                    *head = start as u32 + 1;
                    return Some(payload);
                }
            }
            None
        })
    }

    /// Returns every block of this invocation to the pool.
    ///
    /// # Safety
    /// The head must meet the requirements of [`Self::allocate`]. Pointers into this
    /// invocation's blocks expire at release.
    pub unsafe fn release(&self, head: &mut u32) {
        with_local_memory(|| {
            let map = unsafe { &mut *self.occupied.get() };
            while *head != 0 {
                let start = (*head - 1) as usize;
                let header = unsafe { self.storage.get().cast::<u64>().add(start).cast::<u32>() };
                let units = unsafe { header.add(1).read() } as usize;
                *head = unsafe { header.read() };
                for i in start..start + units {
                    map[i / 32] &= !(1 << (i % 32));
                }
            }
        })
    }
}

// Managed invocations share the pool across cooperative threads. A critical section also
// excludes an interrupt for the duration of each update to the list and allocation map.
#[cfg(not(target_arch = "riscv32"))]
fn with_local_memory<R>(body: impl FnOnce() -> R) -> R {
    super::critical_section(|| {
        use core::sync::atomic::{Ordering, compiler_fence};
        compiler_fence(Ordering::SeqCst);
        let result = body();
        compiler_fence(Ordering::SeqCst);
        result
    })
}

#[cfg(target_arch = "riscv32")]
fn with_local_memory<R>(body: impl FnOnce() -> R) -> R {
    let status: usize;
    unsafe { core::arch::asm!("csrrci {}, mstatus, 8", out(reg) status, options(nostack)) };
    let result = body();
    if status & 8 != 0 {
        unsafe { core::arch::asm!("csrsi mstatus, 8", options(nostack)) };
    }
    result
}

#[cfg(all(feature = "aot-local-memory", target_os = "none"))]
pub mod runtime {
    use super::LocalMemory;

    // The pool shares the image's statics window with the application's static fields.
    const MAP_WORDS: usize = if cfg!(all(target_arch = "arm", not(target_has_atomic = "32"))) {
        4
    } else {
        8
    };
    static LOCAL_MEMORY: LocalMemory<MAP_WORDS> = LocalMemory::new();

    unsafe extern "C" {
        fn lamella_local_overflow() -> !;
    }

    /// Reserves an aligned, zeroed block for one invocation.
    ///
    /// # Safety
    /// The caller supplies its own live frame's allocation head, initially zero.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn lamella_local_alloc(head: *mut u32, size: usize) -> *mut u8 {
        unsafe { LOCAL_MEMORY.allocate(&mut *head, size) }
            .unwrap_or_else(|| unsafe { lamella_local_overflow() })
    }

    /// Releases every block belonging to the returning invocation.
    ///
    /// # Safety
    /// The caller must pass the live allocation head for this invocation.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn lamella_local_release(head: *mut u32) {
        unsafe { LOCAL_MEMORY.release(&mut *head) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_invocations_release_only_their_own_blocks() {
        let pool = LocalMemory::<1>::new();
        let (mut first, mut second) = (0, 0);
        unsafe {
            assert!(pool.allocate(&mut first, 0).unwrap().is_null());
            let a = pool.allocate(&mut first, 72).unwrap();
            let b = pool.allocate(&mut second, 72).unwrap();
            let c = pool.allocate(&mut first, 72).unwrap();
            assert_eq!((a as usize | b as usize | c as usize) & 7, 0);
            a.write_bytes(13, 72);
            b.write_bytes(21, 72);
            assert!(pool.allocate(&mut second, 9).is_none());
            pool.release(&mut first);
            assert_eq!(first, 0);
            let reused = pool.allocate(&mut first, 72).unwrap();
            assert_eq!(reused, a);
            assert_eq!(core::slice::from_raw_parts(reused, 72), &[0; 72]);
            assert_eq!(core::slice::from_raw_parts(b, 72), &[21; 72]);
            pool.release(&mut second);
            pool.release(&mut first);
            assert!(pool.allocate(&mut first, usize::MAX).is_none());
            assert!(pool.allocate(&mut first, 248).is_some());
            pool.release(&mut first);
        }
    }
}
