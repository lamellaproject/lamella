//! Allocate one string containing exactly the requested number of UTF-16 code units.

#[no_mangle]
extern "C" fn lamella_string_repeat_impl(unit: u32, count: u32) -> *mut u32 {
    // The caller checked the signed count. The allocator checks the byte size
    // and leaves a zero terminator after the last unit (ECMA-334 4th ed 27.6).
    let obj = super::alloc_string(count);
    if !obj.is_null() {
        // The length occupies the first word. The units may include NUL or a
        // lone surrogate, so no conversion to a Unicode scalar is appropriate.
        let units =
            unsafe { core::slice::from_raw_parts_mut(obj.add(1).cast::<u16>(), count as usize) };
        units.fill(unit as u16);
    }
    obj
}
