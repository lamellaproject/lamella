//! The line a serve firmware sends when it panics: where, why, and how much of its heap was in use,
//! written raw over its wire before it stops, so the host reading the port learns the reason
//! rather than a silence.
//!
//! A firmware binary includes this file with `#[path]`, as it includes `one_loaded_image.rs`, and
//! calls [`write_panic_line`] from its `#[panic_handler]` with a `core::fmt::Write` over its wire.
//! Nothing here allocates: the panic it reports is often the heap refusing a request, so the line
//! is written piece by piece as it is formatted, and the heap's figures are read without its lock.

use core::fmt::Write;

/// How much of a heap was in use when the firmware panicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapUse {
    /// The bytes allocated and not yet freed.
    pub live: usize,
    /// The bytes ever carved from the arena: its high-water mark.
    pub carved: usize,
    /// The arena's size in bytes.
    pub arena: usize,
}

/// Writes `!PANIC`, the panic's location, its message and the heap's use, as one line between line
/// breaks, so it stands alone in whatever the host was reading:
///
/// ```text
/// !PANIC at src/module.rs:12:9: memory allocation of 4096 bytes failed (heap 69000 live, 261744 of 262144 carved)
/// ```
///
/// A part left out (no location, no heap figures) leaves its words out.
///
/// # Errors
/// Whatever `out` refuses.
pub fn write_panic_line(
    out: &mut dyn Write,
    location: Option<(&str, u32, u32)>,
    message: &dyn core::fmt::Display,
    heap: Option<HeapUse>,
) -> core::fmt::Result {
    out.write_str("\r\n!PANIC")?;
    if let Some((file, line, column)) = location {
        write!(out, " at {file}:{line}:{column}")?;
    }
    write!(out, ": {message}")?;
    if let Some(heap) = heap {
        write!(out, " (heap {} live, {} of {} carved)", heap.live, heap.carved, heap.arena)?;
    }
    out.write_str("\r\n")
}
