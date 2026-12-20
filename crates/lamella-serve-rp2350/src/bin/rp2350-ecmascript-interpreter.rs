//! The JavaScript firmware for the Raspberry Pi Pico 2 and Pico 2 W (RP2350, Cortex-M33): the
//! ECMAScript engine linked bare-metal, running a program the host precompiled.
//!
//! Built with the `ecmascript-serve` feature, it takes its program from the
//! lamella CLI over the board's own USB port, as the C# and Python firmware do: `lamella run
//! program.js --device <device>` stores the program in the board's flash, runs it and shows its
//! output, and the board runs it again at each reset. The serve tier is `rp2350_bundle_serve.rs`,
//! with this firmware's runner, `rp2350_ecmascript_runner.rs`.
//!
//! The board carries no parser. The host parses the script and precompiles it, and the board runs the
//! precompiled program in place, out of its deploy window in flash. Built with `ecmascript-eval`, it
//! carries the parser too, for `eval`, the `Function` constructor and the generator function
//! constructor: a source the program compiles on the board first asks the run's heap for its room.
//!
//! Its heap is every byte of RAM between the statics and the stack, as the C# firmware's is, and the
//! stack's share is the engine's: a program may use most of it, its calls and every level of its
//! nesting alike, before it gets a `RangeError`, and the rest is the reserve below which the core's
//! stack limit faults.
//!
//! The clock tree is the C# firmware's: `clk_sys` at 150 MHz from the crystal's PLL and `clk_usb` at
//! 48 MHz, which the USB controller needs. `Math.random` starts from the chip's TRNG.
//!
//! Board facts: the generated `bsp/boards/raspberrypi-pico-2` and `bsp/boards/raspberrypi-pico-2-w`
//! bindings; chip registers: RP2350 datasheet. The Pico 2 W's image has the W's board facts and its
//! identity, and no radio: ECMA-262 has no socket.
//!
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-ecmascript-interpreter --profile flash
//!        --target thumbv8m.main-none-eabi --features ecmascript-serve,rp2350
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-ecmascript-interpreter --profile flash
//!        --target thumbv8m.main-none-eabi --features ecmascript-serve,ecmascript-pico-2-w,rp2350
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-ecmascript-interpreter --profile flash
//!        --target thumbv8m.main-none-eabi --features ecmascript-serve,ecmascript-eval,rp2350
//! The first is the Pico 2's released JavaScript firmware, the second the Pico 2 W's, and the third
//! the Pico 2's with `ecmascript-eval`, which the released images leave out.
//! Flash: objcopy to .bin and program at 0x10000000 over the debug probe, or drag a UF2 to BOOTSEL.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

/// The PICOBIN IMAGE_DEF block the RP2350 bootrom validates: a single self-looping block marking an
/// Arm RP2350 EXE (datasheet 5.9.5.1). Without it the bootrom finds no image and never runs this.
#[cfg(target_os = "none")]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".embedded_block")]
#[used]
static IMAGE_DEF: [u32; 5] = [0xffff_ded3, 0x1021_0142, 0x0000_01ff, 0x0000_0000, 0xab12_3579];

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/startup.rs"]
mod startup;

/// The board this image is built for, which its HELLO and its USB product string name.
#[cfg(not(feature = "ecmascript-pico-2-w"))]
const BOARD: u16 = lamella_wire::product_model::PICO2;
#[cfg(feature = "ecmascript-pico-2-w")]
const BOARD: u16 = lamella_wire::product_model::PICO2_W;

#[cfg(all(target_os = "none", not(feature = "ecmascript-pico-2-w")))]
#[path = "../../../../bsp/boards/raspberrypi-pico-2/rust/raspberrypi_pico_2_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(all(target_os = "none", feature = "ecmascript-pico-2-w"))]
#[path = "../../../../bsp/boards/raspberrypi-pico-2-w/rust/raspberrypi_pico_2_w_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
// The board this image names and the flash build.rs sized its deploy window by are its bindings'
// board's: a mismatch fails the build here rather than shipping a board that announces itself wrongly
// or writes past its flash.
#[cfg(target_os = "none")]
const _: () = {
    assert!(BOARD == board_bindings::BOARD_MODEL, "the board block's identity is not its bindings' board");
    assert!(
        rp2350_flash::settings::FLASH_END - 0x1000_0000 == board_bindings::MEMORY_FLASH_SIZE as usize,
        "build.rs sized the deploy window by another board's flash than this firmware's bindings state"
    );
};

#[cfg(target_os = "none")]
#[path = "../../../../csp/rp2350/rust/rp2350_instances.rs"]
#[allow(dead_code)]
mod rp2350_instances;

#[cfg(target_os = "none")]
#[allow(dead_code)]
#[path = "../rp2350_uart.rs"]
mod rp2350_uart;

#[cfg(target_os = "none")]
#[allow(dead_code)]
#[path = "../../../lamella-serve-core/src/systick_clock.rs"]
mod systick_clock;

#[cfg(target_os = "none")]
#[allow(dead_code)]
#[path = "../../../lamella-serve-core/src/rp2350_clocks.rs"]
mod rp2350_clocks;

#[cfg(target_os = "none")]
#[path = "../rp2350_flash.rs"]
mod rp2350_flash;
#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/bare_critical_section.rs"]
mod bare_critical_section;
#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/usb_transport.rs"]
mod usb_transport;
#[cfg(target_os = "none")]
#[path = "../rp2350_usb.rs"]
mod rp2350_usb;
#[cfg(target_os = "none")]
#[path = "../rp2350_bundle_serve.rs"]
mod bundle_serve;
#[cfg(target_os = "none")]
#[path = "../rp2350_bundle_window.rs"]
mod bundle_window;
#[cfg(target_os = "none")]
#[path = "../rp2350_ecmascript_runner.rs"]
mod runner;

#[cfg(target_os = "none")]
#[path = "../rp2350_board_heap.rs"]
mod board_heap;
#[cfg(target_os = "none")]
use ecmascript::{cycles, run_heap};

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/rp2350_trng.rs"]
mod rp2350_trng;

#[cfg(target_os = "none")]
mod ecmascript {
    extern crate alloc;

    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use crate::board_bindings as board;
    use crate::rp2350_clocks;
    use crate::rp2350_instances as chip;
    use crate::rp2350_uart as uart;

    unsafe extern "C" {
        /// The first byte past the statics (`memory-rp2350.x`), where the heap starts.
        static mut _sheap: u8;
        /// The stack's floor (`memory-rp2350.x`): where the heap ends, and the lowest address the
        /// stack may reach.
        static _stack_floor: u8;
    }

    /// The heap: every byte of RAM between the statics and the stack's floor, as the link laid it
    /// out.
    fn heap() -> (*mut u8, usize) {
        let start = core::ptr::addr_of_mut!(_sheap);
        let end = core::ptr::addr_of!(_stack_floor) as usize;
        (start, end - start as usize)
    }

    /// Hands the core the stack's floor (ARMv8-M `MSPLIM`), so a stack that outgrows its share
    /// faults instead of writing into the heap below it.
    fn guard_stack() {
        let floor = core::ptr::addr_of!(_stack_floor) as u32;
        unsafe { core::arch::asm!("msr MSPLIM, {0}", in(reg) floor, options(nomem, nostack, preserves_flags)) };
    }

    #[global_allocator]
    static ALLOCATOR: crate::board_heap::BoardHeap = crate::board_heap::BoardHeap::empty();

    use crate::board_heap::SERVE_REGION_BYTES;

    /// The least room a run is given a region of its own with. A heap with less than that and the
    /// serve tier's region stays one region, and its runs are not made whole between them.
    const LEAST_RUNS_REGION_BYTES: usize = 64 * 1024;

    /// The engine's heap probe: the bytes in use in the runs' region, in the allocator's whole
    /// blocks, and the region's size.
    fn heap_probe() -> (usize, usize) {
        ALLOCATOR.run_probe(heap().1)
    }

    /// The heap of a run, as the runner asks for it: a run's requests come from the runs' region,
    /// which is made whole again after the run when nothing in it is live.
    pub(crate) mod run_heap {
        pub(crate) fn begin() {
            super::ALLOCATOR.begin_run();
        }

        pub(crate) fn end() -> bool {
            super::ALLOCATOR.end_run()
        }

        pub(crate) fn to_serve() -> bool {
            super::ALLOCATOR.to_serve()
        }

        pub(crate) fn resume(in_run: bool) {
            super::ALLOCATOR.resume(in_run);
        }

        pub(crate) fn serve_high_water() -> (usize, usize) {
            super::ALLOCATOR.serve_high_water()
        }
    }

    /// The core's cycle counter (the ARMv8-M DWT's `CYCCNT`), which a run's profile reads: it counts
    /// processor clock cycles and wraps at 2^32, about 28 seconds at 150 MHz.
    pub(crate) mod cycles {
        const DEMCR: usize = 0xe000_edfc;
        const DEMCR_TRCENA: u32 = 1 << 24;
        const DWT_CTRL: usize = 0xe000_1000;
        const DWT_CYCCNT: usize = 0xe000_1004;

        /// Starts the counter from 0.
        pub(crate) fn start() {
            unsafe {
                let demcr = core::ptr::read_volatile(DEMCR as *const u32);
                core::ptr::write_volatile(DEMCR as *mut u32, demcr | DEMCR_TRCENA);
                core::ptr::write_volatile(DWT_CYCCNT as *mut u32, 0);
                let ctrl = core::ptr::read_volatile(DWT_CTRL as *const u32);
                core::ptr::write_volatile(DWT_CTRL as *mut u32, ctrl | 1);
            }
        }

        /// The cycles counted since [`start`].
        pub(crate) fn now() -> u32 {
            unsafe { core::ptr::read_volatile(DWT_CYCCNT as *const u32) }
        }
    }

    #[panic_handler]
    fn panic(info: &core::panic::PanicInfo) -> ! {
        uart::str("\r\n[js] firmware abort ");
        if let Some(location) = info.location() {
            uart::str(location.file());
            uart::str(":");
            uart::decimal(location.line() as usize);
        }
        if let Some(message) = info.message().as_str() {
            uart::str(" ");
            uart::str(message);
        }
        uart::str(" heap ");
        uart::decimal(ALLOCATOR.in_use());
        uart::str(" of ");
        uart::decimal(heap().1);
        uart::str(", carved ");
        uart::decimal(ALLOCATOR.carved());
        let failed = ALLOCATOR.failed_request();
        if failed != 0 {
            uart::str(" failed-alloc=");
            uart::decimal(failed);
        }
        uart::str("\r\n");
        crate::bundle_serve::reset_after_fault()
    }

    /// Any exception or fault vector lands here, and the board resets into its serve loop.
    ///
    /// It lifts the stack's limit before anything pushes. A fault the limit raised leaves the stack
    /// at its floor, so a handler whose first push went below it would fault again inside the fault
    /// and lock the core up instead of resetting it.
    #[unsafe(no_mangle)]
    #[unsafe(naked)]
    pub extern "C" fn fault() -> ! {
        core::arch::naked_asm!(
            "movs r0, #0",
            "msr MSPLIM, r0",
            "b {recover}",
            recover = sym recover_from_fault,
        )
    }

    extern "C" fn recover_from_fault() -> ! {
        uart::str("\r\n[js] fault\r\n");
        crate::bundle_serve::reset_after_fault()
    }

    fn write_register(address: usize, value: u32) {
        unsafe { core::ptr::write_volatile(address as *mut u32, value) };
    }

    /// Point the vector table at the flash base so faults reach [`fault`] (the bootrom does not
    /// guarantee VTOR).
    const SCB_VTOR: usize = 0xe000_ed08;

    /// Starts the Cortex-M SysTick counter, free-running on the processor clock with the full 24-bit
    /// reload: the counter the shared monotonic clock folds.
    fn systick_start() {
        const SYST_CSR: usize = 0xe000_e010;
        const SYST_RVR: usize = 0xe000_e014;
        const SYST_CVR: usize = 0xe000_e018;
        write_register(SYST_RVR, 0x00ff_ffff);
        write_register(SYST_CVR, 0);
        write_register(SYST_CSR, 0b101); // ENABLE | CLKSOURCE = processor
    }

    /// Whether the installed clock was seen moving, which the HELLO says.
    static CLOCK_RUNS: AtomicBool = AtomicBool::new(false);

    /// Installs the monotonic clock when the clock tree says what rate it runs at, and answers
    /// whether it runs. No fallback number: a plausible constant would make every duration wrong
    /// while the board, timing itself, agreed with itself.
    fn install_clock() -> bool {
        let tree = rp2350_clocks::read_tree(
            chip::CLOCKS_BASE as usize,
            chip::PLL_SYS_BASE as usize,
            chip::PLL_USB_BASE as usize,
        );
        match rp2350_clocks::clk_sys_hz_from(&tree, board::XOSC_HZ_PLL_150_48) {
            Some(clk_sys_hz) => {
                let source = crate::systick_clock::install(clk_sys_hz);
                let runs = matches!(source, crate::systick_clock::ClockSource::Running);
                CLOCK_RUNS.store(runs, Ordering::Relaxed);
                runs
            }
            None => {
                uart::str("[js] no clock: clk_sys runs from ");
                uart::str(rp2350_clocks::clk_sys_source_name(&tree));
                uart::str(", whose rate is not derivable\r\n");
                false
            }
        }
    }

    /// The part's own registers, for the TRNG driver.
    struct Part;

    impl crate::rp2350_trng::Registers for Part {
        fn read(&mut self, address: usize) -> u32 {
            unsafe { core::ptr::read_volatile(address as *const u32) }
        }
        fn write(&mut self, address: usize, value: u32) {
            write_register(address, value);
        }
    }

    /// How many seeds this boot has drawn: one for each run.
    static SEEDS_DRAWN: AtomicU32 = AtomicU32::new(0);

    /// The seed `Math.random` starts from, drawn for each run: the TRNG's, else one made of the board's
    /// own id, the chip id, the clock and the count of runs, so two runs of one boot and two boards
    /// differ. The TRNG is asked only while the clock runs, which is what bounds its wait.
    fn seed() -> u64 {
        let draw = SEEDS_DRAWN.fetch_add(1, Ordering::Relaxed);
        let mut bytes = [0u8; 8];
        let from_trng = CLOCK_RUNS.load(Ordering::Relaxed)
            && crate::rp2350_trng::start(
            &mut Part,
            chip::RESETS_BASE as usize,
            chip::RESETS_CLR_BASE as usize,
            chip::TRNG_RESET_MASK,
            chip::TRNG_BASE as usize,
        ) && crate::rp2350_trng::fill(&mut Part, chip::TRNG_BASE as usize, &mut bytes, &mut || {
            crate::systick_clock::now_ms()
        });
        if from_trng {
            u64::from_le_bytes(bytes)
        } else {
            const SYSINFO_CHIP_ID: usize = 0x4000_0000;
            let chip_id = unsafe { core::ptr::read_volatile(SYSINFO_CHIP_ID as *const u32) };
            let board = crate::rp2350_usb::device_id()
                .to_le_bytes()
                .iter()
                .fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
            board ^ u64::from(chip_id) ^ crate::systick_clock::now_ms().rotate_left(17) ^ u64::from(draw).rotate_left(41)
        }
    }

    /// What the HELLO says this board is, as the C# firmware says it of the same board: the board's
    /// model, the chip's SW-DP IDCODE and its SYSINFO chip id, and the one runtime it holds,
    /// ECMAScript.
    fn serve_identity() -> lamella_wire::TargetIdentity {
        use crate::BOARD;
        use lamella_wire::{Surface, TargetIdentity, chip_id_kind, msg};
        const RP2350_DPIDR: u32 = 0x4c01_3477;
        const SYSINFO_CHIP_ID: usize = 0x4000_0000;
        let chip_id = unsafe { core::ptr::read_volatile(SYSINFO_CHIP_ID as *const u32) };
        let mut chip = [0u8; 8];
        chip[..4].copy_from_slice(&RP2350_DPIDR.to_le_bytes());
        chip[4..].copy_from_slice(&chip_id.to_le_bytes());
        TargetIdentity {
            product_model: BOARD,
            arch: lamella_wire::arch::from_target_triple(env!("LAMELLA_TARGET_TRIPLE")),
            ..TargetIdentity::default()
        }
        .with_chip_id(chip_id_kind::DEBUG_PORT_AND_DEVICE_ID, &chip)
        .with_surface(Surface { tier: msg::tier::ECMASCRIPT, ..Surface::default() })
    }

    /// The post-startup entry (`startup::reset` has zeroed .bss and copied .data).
    #[unsafe(no_mangle)]
    pub extern "C" fn lamella_main() -> ! {
        write_register(SCB_VTOR, 0x1000_0000);
        let (start, bytes) = heap();
        let runs = bytes.checked_sub(SERVE_REGION_BYTES).filter(|&runs| runs >= LEAST_RUNS_REGION_BYTES);
        unsafe {
            match runs {
                Some(runs) => {
                    ALLOCATOR.init(start, SERVE_REGION_BYTES);
                    ALLOCATOR.init_run_region(start.add(SERVE_REGION_BYTES), runs);
                }
                None => ALLOCATOR.init(start, bytes),
            }
        }
        guard_stack();
        crate::rp2350_usb::detach_at_boot();
        uart::init();
        uart::str("[js] boot, heap ");
        uart::decimal(bytes / 1024);
        match runs {
            Some(runs) => {
                uart::str(" KiB, ");
                uart::decimal(runs / 1024);
                uart::str(" KiB of it for runs\r\n");
            }
            None => uart::str(" KiB, too little to give runs a region of their own, so runs are not made whole between them\r\n"),
        }
        let usb_clock = crate::rp2350_usb::clocks_init();
        systick_start();
        let clock_runs = install_clock();
        const USB_PRODUCT: &str = lamella_wire::link_product_string!(crate::BOARD);
        let link = usb_clock.then(|| {
            crate::bundle_serve::link_with(|bus| {
                crate::usb_transport::build_device(bus, USB_PRODUCT, crate::rp2350_usb::serial_number())
            })
        });
        crate::bundle_serve::boot(crate::bundle_serve::Boot {
            link,
            identity: serve_identity(),
            setup: crate::runner::Setup { clock_runs, seed, heap: heap_probe },
            clock_runs: CLOCK_RUNS.load(Ordering::Relaxed),
            built_in: &[],
        })
    }
}

#[cfg(not(target_os = "none"))]
fn main() {
    let board = lamella_wire::product_model::name(BOARD).unwrap_or("board");
    eprintln!(
        "rp2350-ecmascript-interpreter is the {board} JavaScript firmware; build it for thumbv8m.main-none-eabi \
         (see its Build lines) and write it to the board."
    );
}
