//! The device collector keeps one record per request to finalize an object.

use crate::Ref;

// A null object marks a free record. Otherwise the link holds REGISTERED
// until the collector puts the record on the pending queue. The high bit
// cancels one call without losing its place if the program restores it.
const SUPPRESSED: u32 = 1 << 31;
const REGISTERED: u32 = SUPPRESSED - 1;
const END: u32 = REGISTERED - 1;

/// One slot in the storage the runtime supplies to [`Finalizers`].
#[derive(Clone, Copy)]
pub struct Record {
    object: Ref,
    link: u32,
}

impl Record {
    /// An unused slot for initializing the pool.
    pub const EMPTY: Self = Self {
        object: Ref::NULL,
        link: END,
    };

    fn registered(&self) -> bool {
        self.link & !SUPPRESSED == REGISTERED
    }
}

/// The collector and the finalizer service share this pool. The runtime
/// reserves its storage outside the moving heap. The service leaves the
/// current call at the head of the queue until the call returns, so even a
/// collection inside the finalizer sees that object as a root.
pub struct Finalizers<'a> {
    records: &'a mut [Record],
    free: u32,
    head: u32,
    tail: u32,
    running: bool,
}

impl<'a> Finalizers<'a> {
    /// Initializes an empty registry with room for one request per slot.
    pub fn new(records: &'a mut [Record]) -> Self {
        assert!(records.len() <= END as usize);
        let mut free = END;
        for (i, record) in records.iter_mut().enumerate().rev() {
            *record = Record {
                object: Ref::NULL,
                link: free,
            };
            free = i as u32;
        }
        Self {
            records,
            free,
            head: END,
            tail: END,
            running: false,
        }
    }

    /// Returns whether a new allocation can register without collecting.
    #[must_use]
    pub fn has_room(&self) -> bool {
        self.free != END
    }

    /// Registers a new object before its constructor starts. The caller must
    /// supply a non-null payload address in the heap this registry serves.
    /// A full pool returns false and leaves every existing request intact.
    #[must_use]
    pub fn register(&mut self, object: Ref) -> bool {
        if !self.has_room() || object.is_null() {
            return false;
        }
        let slot = &mut self.records[self.free as usize];
        self.free = slot.link;
        *slot = Record {
            object,
            link: REGISTERED,
        };
        true
    }

    /// Restores a suppressed request or registers an additional call for
    /// the same object. A finalizer may request another call for itself.
    #[must_use]
    pub fn reregister(&mut self, object: Ref) -> bool {
        for record in self.records.iter_mut() {
            if record.object == object && record.link & SUPPRESSED != 0 {
                record.link &= !SUPPRESSED;
                return true;
            }
        }
        self.register(object)
    }

    /// Cancels the next call for this object. Repeating the request has no
    /// further effect. A call already in progress runs to completion.
    pub fn suppress(&mut self, object: Ref) {
        let mut cursor = self.head;
        while cursor != END {
            let record = &mut self.records[cursor as usize];
            if record.object == object && !(self.running && cursor == self.head) {
                record.link |= SUPPRESSED;
                return;
            }
            cursor = record.link & !SUPPRESSED;
        }
        for record in self.records.iter_mut() {
            if record.object == object && record.registered() {
                record.link |= SUPPRESSED;
                return;
            }
        }
    }

    /// A waiter must wait for both queued calls and the call in progress.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.head != END
    }

    /// Starts one pending call. The service must pass the returned reference
    /// to a managed root before it permits another collection. After the call
    /// it releases the record with [`Self::complete`].
    pub fn take_ready(&mut self) -> Option<Ref> {
        if self.running {
            return None;
        }
        while self.has_pending() {
            let record = self.records[self.head as usize];
            if record.link & SUPPRESSED == 0 {
                self.running = true;
                return Some(record.object);
            }
            self.pop();
        }
        None
    }

    /// Releases only the current request, even if the finalizer registers
    /// its object again or the object moves during the call.
    pub fn complete(&mut self) {
        assert!(self.running);
        self.running = false;
        self.pop();
    }

    fn pop(&mut self) {
        let index = self.head;
        self.head = self.records[index as usize].link & !SUPPRESSED;
        if self.head == END {
            self.tail = END;
        }
        self.release(index);
    }

    fn release(&mut self, index: u32) {
        self.records[index as usize] = Record {
            object: Ref::NULL,
            link: self.free,
        };
        self.free = index;
    }
}

/// The collector specializes these operations away when the image has
/// no finalizable classes.
pub(crate) trait Finalization {
    fn mark_stack() -> impl AsMut<[u32]>;
    fn pending_roots(&self, visit: impl FnMut(Ref));
    fn stage_pending(&mut self, live: impl FnMut(Ref) -> bool) -> bool;
    fn forward_entries(&mut self, forward: impl FnMut(Ref) -> Ref);
}

impl Finalization for () {
    fn mark_stack() -> impl AsMut<[u32]> {
        [0; crate::heap::MARK_STACK]
    }

    fn pending_roots(&self, _: impl FnMut(Ref)) {}
    fn stage_pending(&mut self, _: impl FnMut(Ref) -> bool) -> bool {
        false
    }
    fn forward_entries(&mut self, _: impl FnMut(Ref) -> Ref) {}
}

impl Finalization for &mut Finalizers<'_> {
    // A finalizer can collect from a worker stack. Leave room for its
    // managed frames and the root walk. If the work list fills up, the
    // collector finishes by scanning the marked objects again.
    fn mark_stack() -> impl AsMut<[u32]> {
        [0; 8]
    }

    fn pending_roots(&self, mut visit: impl FnMut(Ref)) {
        let mut cursor = self.head;
        while cursor != END {
            let record = self.records[cursor as usize];
            visit(record.object);
            cursor = record.link & !SUPPRESSED;
        }
    }

    // Decide every registration against the same marks. Marking a queued
    // object here would hide other members of an unreachable cycle.
    fn stage_pending(&mut self, mut live: impl FnMut(Ref) -> bool) -> bool {
        let mut added = false;
        for i in 0..self.records.len() {
            let record = self.records[i];
            if !record.registered() || live(record.object) {
                continue;
            }
            if record.link & SUPPRESSED != 0 {
                self.release(i as u32);
                continue;
            }
            if self.tail == END {
                self.head = i as u32;
            } else {
                let tail = &mut self.records[self.tail as usize];
                tail.link = (tail.link & SUPPRESSED) | i as u32;
            }
            self.tail = i as u32;
            self.records[i].link = END;
            added = true;
        }
        added
    }

    fn forward_entries(&mut self, mut forward: impl FnMut(Ref) -> Ref) {
        for record in self.records.iter_mut() {
            if !record.object.is_null() {
                record.object = forward(record.object);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(mut registry: &mut Finalizers<'_>, object: Ref) -> usize {
        registry.stage_pending(|_| false);
        let mut count = 0;
        while let Some(ready) = registry.take_ready() {
            assert_eq!(ready, object);
            count += 1;
            registry.complete();
        }
        count
    }

    #[test]
    fn each_request_adds_one_call_unless_it_restores_a_suppressed_call() {
        let object = Ref(8);
        for (extra, suppress, restore, expected) in [
            (0, false, false, 1),
            (2, false, false, 3),
            (0, true, false, 0),
            (0, true, true, 1),
            (1, true, false, 1),
            (1, true, true, 2),
        ] {
            let mut records = [Record::EMPTY; 3];
            let mut registry = Finalizers::new(&mut records[..extra + 1]);
            assert!(registry.register(object));
            for _ in 0..extra {
                assert!(registry.reregister(object));
            }
            if suppress {
                registry.suppress(object);
                registry.suppress(object);
            }
            if restore {
                assert!(registry.reregister(object));
            }
            assert!(!registry.has_room());
            assert_eq!(drain(&mut registry, object), expected);
            assert_eq!(drain(&mut registry, object), 0);
            for _ in 0..=extra {
                assert!(registry.register(object));
            }
            assert!(!registry.has_room());
        }
    }

    #[test]
    fn exhaustion_never_drops_a_request_or_reuses_the_active_slot() {
        assert_eq!(core::mem::size_of::<Record>(), 8);
        let a = Ref(8);
        let b = Ref(16);
        assert!(!Finalizers::new(&mut []).register(a));
        let mut records = [Record::EMPTY];
        let mut registry = Finalizers::new(&mut records);
        assert!(!registry.register(Ref::NULL));
        assert!(registry.register(a));
        assert!(!registry.register(b));
        assert!((&mut registry).stage_pending(|_| false));
        assert!(!registry.register(b));
        assert_eq!(registry.take_ready(), Some(a));
        assert!(registry.has_pending());
        assert_eq!(registry.take_ready(), None);
        assert!(!registry.reregister(a));
        registry.complete();
        assert!(!registry.has_pending());
        assert!(registry.register(b));
        assert_eq!(drain(&mut registry, b), 1);
    }

    #[test]
    fn suppressing_a_queued_call_skips_only_that_call_when_the_queue_grows() {
        let mut records = [Record::EMPTY; 3];
        let mut registry = Finalizers::new(&mut records);
        let a = Ref(8);
        let b = Ref(16);
        assert!(registry.register(a));
        assert!(registry.reregister(a));
        assert!((&mut registry).stage_pending(|_| false));
        assert_eq!(registry.take_ready(), Some(a));
        registry.suppress(a);
        registry.suppress(a);
        assert!(registry.register(b));
        assert!((&mut registry).stage_pending(|object| object == a));
        registry.complete();
        assert_eq!(registry.take_ready(), Some(b));
        registry.complete();
        assert!(!registry.has_pending());
        assert!(registry.register(a));
        assert!((&mut registry).stage_pending(|_| false));
        registry.suppress(a);
        assert!(registry.reregister(a));
        assert_eq!(registry.take_ready(), Some(a));
        registry.complete();
        assert_eq!(registry.take_ready(), None);
    }
}
