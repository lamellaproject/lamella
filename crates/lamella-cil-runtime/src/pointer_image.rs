//! The integer a pointer converts to: this interpreter's mapping between pointers and integers.
//!
//! ECMA-334 2nd ed 25.4 makes the explicit conversions from a pointer type to `sbyte`, `byte`,
//! `short`, `ushort`, `int`, `uint`, `long` and `ulong`, and back, valid in an unsafe context, and
//! says that the mapping between pointers and integers is implementation-defined. A pointer here is
//! a location -- a variable, an array element, a place in a `stackalloc` buffer -- and not a machine
//! address, so the interpreter defines the mapping itself, as follows. On the AOT tiers a pointer is
//! the machine address, and each conversion gives that address, truncated or extended as the
//! conversion says.
//!
//! - **A pointer's integer is its image**: the image of the storage it points into -- a local, an
//!   argument, a `stackalloc` buffer, an array's elements, a string's characters, an object's fields
//!   or a static -- plus the pointer's byte displacement in that storage. So equal pointers have
//!   equal images, `(long)(p + n) - (long)p` is `n * sizeof(T)`, and for two pointers into one
//!   storage `p - q` is `((long)p - (long)q) / sizeof(T)`.
//! - **An image is a number, not a host address.** For one program and one input it is the same on
//!   every run, on the host and on a device, and it does not change while its storage lives: a
//!   collection that moves an array leaves its elements' images where they were. (An element of an
//!   array of native ints is as far from the next as the target's pointer width, as in memory.)
//! - **Every image is at least 2^30 and below 2^31**, and the null pointer's is 0. So `(int)p`,
//!   `(uint)p`, `(long)p` and `(ulong)p` are one number, the native integer means the same on every
//!   target, and a narrower conversion keeps that number's low bits, as for any integer.
//! - **Every storage's image is a multiple of 16**, so a pointer is aligned as it would be in
//!   memory: a pointer to an `int` variable or element is a multiple of 4, `((int)p & 3) == 0`, and
//!   rounding a pointer up to a boundary of 16 or less lands where it would.
//! - **A storage is given its image the first time a pointer into it becomes an integer**, so a
//!   program that never converts one pays nothing. A method's locals, arguments and `stackalloc`
//!   buffers take their images by where the call sits -- its thread, the run it is part of (a nested
//!   run, such as an attribute's constructor, is a run of its own) and its depth -- so a later call at
//!   the same depth uses the images an earlier one used, as a stack reuses its memory; the images of
//!   a collected array, string or object are given to later storages.
//! - **An image converted back to a pointer type is that pointer**, while its storage lives:
//!   `(int*)(long)p == p`, and the result reads and writes what `p` does. Any other integer converts
//!   to a pointer that compares and converts as that integer and cannot be read through, as before.
//! - **An image kept after its storage ended converts back to the storage that holds the image
//!   then**: a variable of a call that has returned, to the variable a later call at the same depth
//!   keeps in that place; a collected object's, to the storage its images were given to. Reading or
//!   writing through such a pointer is undefined in C# (ECMA-334 2nd ed 25.5.1: the address of a
//!   variable after the end of its lifetime is an invalid value), and the interpreter does not tell
//!   one call at a depth from the next, as a stack does not. What it keeps is that the pointer is
//!   only a pointer to that storage, taken where it is: each read and write through it is the one
//!   that pointer makes. A number never becomes an object reference and a reference never becomes
//!   bits, so such a pointer reads a reference only where the variable holds one and makes none, and
//!   the collector follows every reference and pointer by the value it is, whatever the variable
//!   holding it was declared as, so nothing stored through it frees an object still in use.
//! - **A pointer used where an integer is expected** -- compared with an integer, or an operand of
//!   an operation other than adding or subtracting an offset -- is its image.
//! - **A pointer into a struct, an object or an array of structs that holds a pointer, a native int
//!   or a reference has no image**, because that layout is the loading host's pointer width, which a
//!   32-bit board running a program a 64-bit host baked does not share; nor does a pointer into a
//!   struct whose byte layout the loader did not record (an explicit layout, a packing or a size),
//!   whose length the interpreter does not know.
//!   Converting one to an integer stops the program with a trap that says so. So does running out:
//!   if the 2^30 images were ever all in use at once, the next storage to need one would stop the
//!   program rather than be given an image that wraps.

use alloc::vec::Vec;

/// The lowest image a storage is given. Counts, sizes and indices stay far below it, so an integer a
/// program computes for those is never taken for an image.
const FIRST: u32 = 0x4000_0000;
/// One past the highest image, so every image is a non-negative `int`.
const END: u32 = 0x8000_0000;
/// Every storage's image is a multiple of this.
const ALIGNMENT: u32 = 16;

/// A storage a pointer points into, as the image table keys it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Storage {
    /// A frame's variable or `localloc` buffer: the thread, the run the frame belongs to (how many runs
    /// are suspended beneath it: a nested run, an attribute's constructor among them, starts its call
    /// stack again at index 0 while the run that started it still lives), the frame's index in that
    /// run's call stack, and which variable or buffer. Keyed by where the frame sits rather than by
    /// which call it is, so a later call at the same depth reuses the images, as a stack reuses its
    /// memory.
    Frame {
        /// The thread whose call stack holds the frame.
        thread: u32,
        /// How many runs were suspended beneath the frame's own when the image was given.
        nest: u32,
        /// The frame's index in its call stack.
        frame: u32,
        /// A local, an argument or a buffer.
        kind: FrameStorage,
        /// The variable's slot, or the buffer's index among the frame's buffers.
        index: u32,
    },
    /// A heap object's storage -- an array's elements, a string's characters, an object's fields -- by
    /// the object's heap index, which the collector rewrites as it moves the object.
    Object(u32),
    /// A static field's storage, by its slot.
    Static(u32),
}

/// Which of a frame's storages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameStorage {
    /// A local variable.
    Local,
    /// An argument.
    Arg,
    /// A `localloc` buffer.
    Buffer,
}

/// A storage's range of images: `[base, base + len]`, its first byte through one past its last.
#[derive(Clone, Copy, Debug)]
struct Range {
    storage: Storage,
    base: u32,
    /// The storage's length in bytes.
    len: u32,
    /// The images the range holds back, from `base`: `len + 1` rounded up to [`ALIGNMENT`], so one
    /// past the storage's end is never another storage's first byte.
    span: u32,
}

/// The images given so far ([the mapping](self)).
#[derive(Debug, Default)]
pub(crate) struct PointerImages {
    /// The lowest image never given, once any has been (0 before the first).
    next: u32,
    /// The storages that have an image.
    ranges: Vec<Range>,
    /// Ranges of storages that ended, as `(base, span)`, for later storages.
    free: Vec<(u32, u32)>,
}

/// Every image is in use; the conversion that needed a new one cannot have it.
#[derive(Debug)]
pub(crate) struct Exhausted;

impl PointerImages {
    /// Whether no storage has an image yet: then no integer is any pointer's image.
    pub(crate) fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// The image of the byte `displacement` bytes into `storage`, which is `len` bytes long: the
    /// storage's image, given now if it has none, plus the displacement, wrapping at 32 bits as an
    /// address does. A frame's storage reused by a later call with a longer variable or buffer is
    /// given a new range, and the old one is freed.
    pub(crate) fn image(&mut self, storage: Storage, len: u32, displacement: u32) -> Result<u32, Exhausted> {
        if let Some(at) = self.ranges.iter().position(|range| range.storage == storage) {
            let range = self.ranges[at];
            if range.len >= len {
                return Ok(range.base.wrapping_add(displacement));
            }
            self.ranges.swap_remove(at);
            self.free.push((range.base, range.span));
        }
        let span = len
            .checked_add(ALIGNMENT)
            .map(|padded| padded & !(ALIGNMENT - 1))
            .ok_or(Exhausted)?;
        let base = self.allocate(span)?;
        self.ranges.push(Range { storage, base, len, span });
        Ok(base.wrapping_add(displacement))
    }

    /// A range of `span` images: the first freed range long enough, or the next ones never given.
    fn allocate(&mut self, span: u32) -> Result<u32, Exhausted> {
        if let Some(at) = self.free.iter().position(|&(_, free)| free >= span) {
            let (base, free) = self.free[at];
            if free == span {
                self.free.swap_remove(at);
            } else {
                self.free[at] = (base + span, free - span);
            }
            return Ok(base);
        }
        let base = if self.next == 0 { FIRST } else { self.next };
        let end = base.checked_add(span).filter(|&end| end <= END).ok_or(Exhausted)?;
        self.next = end;
        Ok(base)
    }

    /// The storage whose range holds the integer `value`, and the displacement into it: `None` for an
    /// integer that is no storage's image.
    pub(crate) fn storage_at(&self, value: i64) -> Option<(Storage, u32)> {
        let image = u32::try_from(value).ok().filter(|&image| (FIRST..END).contains(&image))?;
        self.ranges
            .iter()
            .find(|range| image >= range.base && image - range.base <= range.len)
            .map(|range| (range.storage, image - range.base))
    }

    /// The collector's pass over the objects' ranges: a surviving object's range follows it to its
    /// new index (`remap[old]`), and a collected object's range is freed for later storages. A
    /// storage's image is not a reference, so it keeps nothing alive.
    #[cfg(feature = "gc")]
    pub(crate) fn relocate(&mut self, remap: &[Option<u32>]) {
        let free = &mut self.free;
        self.ranges.retain_mut(|range| {
            let Storage::Object(index) = range.storage else {
                return true;
            };
            match remap.get(index as usize).copied().flatten() {
                Some(moved) => {
                    range.storage = Storage::Object(moved);
                    true
                }
                None => {
                    free.push((range.base, range.span));
                    false
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(frame: u32, index: u32) -> Storage {
        Storage::Frame { thread: 1, nest: 0, frame, kind: FrameStorage::Local, index }
    }

    #[test]
    fn a_storage_is_given_one_aligned_image_and_keeps_it() {
        let mut images = PointerImages::default();
        assert!(images.is_empty());
        let first = images.image(local(0, 0), 4, 0).unwrap();
        assert_eq!(first, FIRST);
        assert_eq!(images.image(local(0, 0), 4, 0).unwrap(), first);
        assert_eq!(images.image(local(0, 0), 4, 4).unwrap(), first + 4);
        let second = images.image(local(0, 1), 8, 0).unwrap();
        assert_eq!(second % ALIGNMENT, 0);
        assert!(second > first + 4, "one past the first storage's end is not the second's first byte");
        assert_eq!(images.storage_at(i64::from(first + 4)), Some((local(0, 0), 4)));
        assert_eq!(images.storage_at(i64::from(second + 3)), Some((local(0, 1), 3)));
        assert_eq!(images.storage_at(0), None);
        assert_eq!(images.storage_at(5), None);
    }

    #[cfg(feature = "gc")]
    #[test]
    fn a_collected_objects_range_is_reused_and_a_survivors_follows_it() {
        let mut images = PointerImages::default();
        let dead = images.image(Storage::Object(3), 40, 0).unwrap();
        let kept = images.image(Storage::Object(5), 8, 2).unwrap() - 2;
        let mut remap = alloc::vec![None; 6];
        remap[5] = Some(1);
        images.relocate(&remap);
        assert_eq!(images.storage_at(i64::from(dead)), None);
        assert_eq!(images.storage_at(i64::from(kept)), Some((Storage::Object(1), 0)));
        assert_eq!(images.image(Storage::Object(1), 8, 0).unwrap(), kept, "a moved object keeps its image");
        assert_eq!(images.image(Storage::Object(2), 16, 0).unwrap(), dead, "a freed range is given again");
    }

    #[test]
    fn a_frame_storage_reused_with_a_longer_variable_moves_to_a_new_range() {
        let mut images = PointerImages::default();
        let short = images.image(local(2, 0), 4, 0).unwrap();
        let long = images.image(local(2, 0), 64, 0).unwrap();
        assert_ne!(short, long);
        assert_eq!(images.storage_at(i64::from(long + 64)), Some((local(2, 0), 64)));
        assert_eq!(images.image(local(2, 0), 4, 0).unwrap(), long, "a shorter variable fits the range");
    }

    #[test]
    fn running_out_of_images_is_an_error_and_never_a_wrapped_image() {
        let mut images = PointerImages::default();
        assert!(images.image(Storage::Static(0), END - FIRST - ALIGNMENT, 0).is_ok());
        assert!(images.image(Storage::Static(1), ALIGNMENT, 0).is_err());
    }
}
