// Keep Thread.Start and the native caller of Main beside the scheduler's
// wait helpers. An archive link can then omit them even when it includes
// the allocator and the ordinary collector.
use super::collector::collect_device_heap as collect;
use super::worker_stack_top as current_stack_top;
use super::{
    in_flight_pair, join_turn, lamella_thread_start, Scheduler, ThreadContext,
    MAX_THREADS, PLACES,
};
#[cfg(target_arch = "riscv32")]
use super::{with_interrupts_masked, SCHED};
use core::ptr;
use lamella_gc::DeviceHeap;

macro_rules! worker_prefix {
    () => {
        ""
    };
}
extern "C" {
    fn f0() -> u32;
}

fn state() -> *mut Scheduler {
    #[cfg(target_arch = "arm")]
    {
        extern "C" {
            static mut __lamella_worker_scheduler: [u8; core::mem::size_of::<Scheduler>()];
        }
        ptr::addr_of_mut!(__lamella_worker_scheduler).cast()
    }
    #[cfg(target_arch = "riscv32")]
    {
        SCHED
    }
}

include!("workers.rs");
