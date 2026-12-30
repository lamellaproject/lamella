//! Collector controls shared by ARM and RISC-V.

use super::*;

// This is a read of immutable data. The managed caller then calls
// lamella_gc_alloc at a normal safepoint with the target still rooted.
#[no_mangle]
extern "C" fn lamella_gc_weak_cell_type() -> *const lamella_gc::DeviceTypeDesc {
    lamella_gc::DeviceTypeDesc::weak_cell()
}

anchor_seam_shim!("lamella_gc_force");
anchor_seam_shim!("lamella_gc_wait");
anchor_seam_shim!("lamella_gc_reregister");

#[no_mangle]
extern "C" fn lamella_gc_force_impl() -> u32 {
    // Before the first allocation the heap is empty.
    let force =
        || unsafe { !collector::heap_adopted() || lamella_gc::lamella_gc_device_collect_now() };
    #[cfg(target_arch = "riscv32")]
    let collected = super::with_interrupts_masked(force);
    #[cfg(target_arch = "arm")]
    let collected = force();
    u32::from(collected)
}

#[no_mangle]
extern "C" fn lamella_gc_wait_impl() {}

#[no_mangle]
extern "C" fn lamella_gc_suppress(_object: u32) {}

#[no_mangle]
extern "C" fn lamella_gc_reregister_impl(_object: u32) -> u32 {
    1
}
