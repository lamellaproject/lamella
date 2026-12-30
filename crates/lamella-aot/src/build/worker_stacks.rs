//! The memory plan shared by the image builder and the two bare-metal
//! archives. The archive defaults serve stand-alone emulator links.
//! A board link supplies the plan for its own RAM before startup.

// Each consumer builds for just one of the two architectures.
#![allow(dead_code)]

pub(crate) const WORKERS: usize = 3;
pub(crate) const MAX_THREADS: usize = 1 + WORKERS;
pub(crate) const MAX_LOCKS: usize = 8;

// The image builder fills these two consecutive words in the ARM archive.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerStacks {
    pub(crate) base: u32,
    pub(crate) bytes: u32,
}

impl WorkerStacks {
    pub(crate) const fn new(base: u32, ram_bytes: u32) -> Self {
        let bytes = if ram_bytes < 32 * 1024 {
            1024
        } else if ram_bytes < 256 * 1024 {
            4 * 1024
        } else {
            16 * 1024
        };
        Self { base, bytes }
    }

    pub(crate) const fn top(self, place: usize) -> u32 {
        self.base + place as u32 * self.bytes
    }

    pub(crate) const fn end(self) -> u32 {
        self.top(WORKERS)
    }
}

pub(crate) const ARM_BASE: u32 = 0x2000_0000;
pub(crate) const ARM_WORKERS: u32 = ARM_BASE + 0x2000;
pub(crate) const ARM_HIGH_WORKERS: u32 = ARM_BASE + 0x3800;
// The ARM emulator keeps the stacks in its 32 KiB SRAM. Its heap has a
// separate bank. The guarded archive also serves a stand-alone boot image
// with a 512 KiB bank and a 64 KiB window below the statics.
pub(crate) const ARM_EMULATOR: WorkerStacks = WorkerStacks::new(ARM_WORKERS, 32 * 1024);
pub(crate) const ARM_NETWORK: WorkerStacks = WorkerStacks::new(ARM_HIGH_WORKERS, 32 * 1024);
pub(crate) const ARM_GUARDED: WorkerStacks = WorkerStacks::new(ARM_HIGH_WORKERS, 512 * 1024);
// On virt, the scheduler, locks and reactor occupy the page just below
// the first stack. The example with the lower boot stack uses a heap
// ending at 0x8018_0000. The differential runner raises that limit.
pub(crate) const VIRT_SCHEDULER: u32 = 0x8040_4000;
pub(crate) const VIRT_WORKERS: WorkerStacks = WorkerStacks::new(VIRT_SCHEDULER + 4096, 128 * 1024 * 1024);
pub(crate) const VIRT_MAIN_FLOOR: u32 = 0x8018_0000;

// A word after the two heap seed pairs on ARM, or after the reactor
// cells on virt. The scheduler publishes the lowest SP at which another
// callback can start. Task.Dispatch reads it without opening a frame.
pub(crate) const ARM_CALLBACK_LIMIT: u32 = ARM_BASE + 0x110;
pub(crate) const VIRT_CALLBACK_LIMIT: u32 = VIRT_SCHEDULER + 0xC10;
pub(crate) const ARM_SMALL: u32 = 320;
pub(crate) const ARM_MEDIUM: u32 = 1280;
pub(crate) const ARM_LARGE: u32 = 2048;
pub(crate) const RISCV_SMALL: u32 = 1024;
pub(crate) const RISCV_LARGE: u32 = 4608;
