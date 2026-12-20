//! Allocate engine state privately and request record and certificate
//! storage separately. Library calls never select the buffer heap.

use alloc::vec::Vec;

/// Select the heap for allocations made in a synchronous TLS operation.
/// Deallocation must find the owning heap independently of the current scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
    /// The embedding application's normal allocator selection.
    Default,
    /// Engine state, including private keys and traffic secrets.
    Private,
}

/// Switch to an allocation area and return the previous area. The hook
/// must be local to this execution context and must never allocate.
pub type SelectArea = fn(Area) -> Area;

/// Return an empty byte vector with at least the requested capacity for
/// record data or a certificate. Return None when the storage is unavailable.
pub type AllocateBuffer = fn(usize) -> Option<Vec<u8>>;

#[derive(Clone, Copy)]
pub(crate) struct Memory {
    pub select: SelectArea,
    pub allocate: AllocateBuffer,
}

struct Restore(SelectArea, Area);

impl Drop for Restore {
    fn drop(&mut self) {
        (self.0)(self.1);
    }
}

impl Memory {
    pub fn private<T>(self, f: impl FnOnce() -> T) -> T {
        let _restore = Restore(self.select, (self.select)(Area::Private));
        f()
    }

    pub fn buffer(self, capacity: usize) -> Option<Vec<u8>> {
        (self.allocate)(capacity).filter(|v| v.is_empty() && v.capacity() >= capacity)
    }

    pub fn certificate(self, der: &[u8]) -> Option<Vec<u8>> {
        let mut copy = self.buffer(der.len())?;
        copy.extend_from_slice(der);
        Some(copy)
    }
}
