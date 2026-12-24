//! The C# interpreter firmware for RP2350 boards (Cortex-M33 / ARMv8-M): the Raspberry Pi Pico 2
//! and Pico 2 W; the Pimoroni Pico Plus 2, Plus 2 W, Pico LiPo 2 and Pico LiPo 2 XL W; the Adafruit
//! Feather RP2350 with HSTX and the Metro RP2350, each with and without PSRAM; and the SparkFun IoT
//! RedBoard - RP2350. It is the on-device half of a Lamella Link deploy target, taking programs from
//! the lamella CLI. Speaks lamella-wire over UART0 (PL011, TX GP0 / RX GP1, 115200 8N1, on every
//! one of these boards, bridged on a Pico by the Raspberry Pi Debug Probe) and -- with the `usb` feature
//! -- over the chip's own USB port as a driverless-WinUSB device (rp2350_usb.rs: a hand-rolled
//! RP2350 device controller under the shared usb_transport carrier; VID/PID shared with the Lamella
//! Link family, the product string naming the board and the OTP chip id as the unique serial).
//! HELLO / LOAD_* / EXEC / DEPLOY_* work over either carrier, replies following the requester.
//!
//! A chunked DEPLOY_IMAGE streams a baked image into flash at 0x10200000 through the bootrom flash
//! API (rp2350_flash.rs); on reset the boot path runs a stored image on the interpreter, staying
//! interruptible by a host HELLO between step bursts. A panic or fault stamps a retained flag and
//! resets into the command loop, so a crashing app cannot brick the board into a crash loop. Both
//! carriers are polled -- the PL011's 32-byte RX FIFO covers the command and debug loops' poll
//! cadence at 115200, and the USB device controller is serviced by the same polls -- so the vector
//! table carries one interrupt only: IO_IRQ_BANK0, whose handler queues the pin-change events a
//! program's GPIO callbacks hear (rp2350_pin_events.rs).
//!
//! Boot: the RP2350 bootrom scans the first 4 KB for the PICOBIN IMAGE_DEF block (below) and
//! boots the vector table at 0x10000000. Peripheral facts: RP2350 datasheet -- XOSC 12 MHz ->
//! clk_peri; UART0 = PL011 @ 0x40070000, TX GP0 / RX GP1 (funcsel 2); the USB build raises
//! clk_sys to 150 MHz + clk_usb to 48 MHz (rp2350_usb::clocks_init).
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,resident-corlib
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,cyw43
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,pico-plus-2-w
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,pico-plus-2
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,cyw43,tls,system-roots
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,pico-plus-2-w,tls,system-roots
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabihf --features serve,rp2350
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabihf --features serve,rp2350,usb,cyw43,tls,system-roots
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabihf --features serve,rp2350,usb,pico-plus-2-w,tls,system-roots
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,pico-lipo-2
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,pico-lipo-2-xl-w
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,feather-rp2350-hstx
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,feather-rp2350-hstx-psram
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,metro-rp2350
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,metro-rp2350-psram
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,iot-redboard-rp2350
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,pico-plus-2-w,tls-rustls
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabihf --features serve,rp2350,usb,pico-plus-2-w,tls-rustls
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabihf
//!        --features serve,rp2350,usb,pico-plus-2-w,tls-rustls-rsa-client-keys
//! Build: cargo build -p lamella-serve-rp2350 --bin rp2350-csharp-interpreter --profile flash-speed
//!        --target thumbv8m.main-none-eabi --features serve,rp2350,usb,cyw43,tls-rustls
//! The fourth is the Pimoroni Pico Plus 2 W: the third's radio and serve, with that board's own
//! board file and identity. The fifth is the Pimoroni Pico Plus 2: the Pico 2's firmware, with no
//! radio, and likewise that board's own board file and identity. Each build's deploy window runs
//! from 0x10200000 to the end of the flash its board's facts state: 4 MB on the Pico 2 and Pico 2 W,
//! 8 MB on the two Feathers and 16 MB on the other boards.
//! The sixth and seventh are the third and fourth with TLS: `tls` puts the vendored mbedTLS behind
//! the runtime's TLS seam, and `system-roots` adds the bundled CA store. They compile mbedTLS and so
//! need an ARM cross C compiler: `LAMELLA_ARM_GCC`, or `arm-none-eabi-gcc` on PATH (see
//! `lamella-tls-mbedtls`'s README).
//! The eighth, ninth and tenth are hard-float builds of the first and of the two TLS builds: the same
//! firmware for `thumbv8m.main-none-eabihf`, where single-precision arithmetic runs on the M33's FPU.
//! Its FPU has no double-precision instructions, so `double` stays in software on both targets.
//! The third is the Pico 2 W, and it is listed for the reason the second is: a build gate covers the
//! feature combinations it is GIVEN, and this one selects a whole board file, a driver crate and a
//! network stack that the other two compile nothing of.
//! The second is the DEPLOY tier this board is demonstrated on -- the native-USB carrier alongside
//! the UART, and a flash-resident corlib so a deployed artifact can be the program's PE alone. It
//! is listed as its own recipe because a build gate only covers the feature combinations it is
//! given, and this one selects `#[cfg]` arms the base build compiles nothing of.
//! The eleventh is the Pico 2's released firmware: the second without the flash-resident corlib, the
//! build installed on a Pico 2 that has no Lamella firmware yet. It is listed so that a build gate
//! compiles the exact firmware users receive, not only the builds around it.
//! The twelfth to the eighteenth are the released firmware of the other seven boards, one each: the
//! Pimoroni Pico LiPo 2 and Pico LiPo 2 XL W, the Adafruit Feather RP2350 with HSTX, with and without
//! PSRAM, the Adafruit Metro RP2350, with and without PSRAM, and the SparkFun IoT RedBoard - RP2350.
//! The LiPo 2 XL W's runs its radio, which is on the Pico 2 W's four lines. The RedBoard's has no
//! Wi-Fi: its radio is on GP24, GP36, GP37 and GP38, which the driver does not run.
//! The three before the last are the Pico Plus 2 W's with the rustls client: the soft-float build, the
//! hard-float build, and the hard-float build that also accepts client certificates with RSA keys. No
//! released firmware accepts those; that build is listed so that a build gate compiles the RSA signing
//! code for the chip.
//! The last is the Pico 2 W's released firmware, with the rustls client. That board has no PSRAM, so
//! the end of its SRAM heap holds the TLS engine's own allocations, its record buffers and its
//! certificate copies, and each session's record queues are smaller.
//! The PSRAM of the two Plus 2s, the two LiPo 2s and the RedBoard joins the heap at boot.
//! With tls-rustls its start holds the TLS engine's record buffers and certificate copies.
//! The two Adafruit boards with PSRAM run from the flash and the chip's SRAM, since no document of their
//! maker prints the PSRAM's part, and the bring-up is told that part's commands and timing.
//! Flash: objcopy to .bin; program at 0x10000000 over a debug probe.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

/// The PICOBIN IMAGE_DEF block the RP2350 bootrom validates: a single self-looping block
/// marking an Arm RP2350 EXE (datasheet 5.9.5.1).
#[cfg(target_os = "none")]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".embedded_block")]
#[used]
static IMAGE_DEF: [u32; 5] = [0xffff_ded3, 0x1021_0142, 0x0000_01ff, 0x0000_0000, 0xab12_3579];

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/startup.rs"]
mod startup;

#[cfg(target_os = "none")]
#[path = "../rp2350_flash.rs"]
mod rp2350_flash;

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/one_loaded_image.rs"]
mod one_loaded_image;

// THE BOARD, ONE BLOCK EACH: its generated bindings (the board's console pins, clock plan and
// memory, as its facts state them), the identity the firmware answers a host with, and the
// descriptor that states its PSRAM, if it fits one: the PSRAM's select, and the part where the PSRAM
// joins the heap. A board feature picks its block; with none, the board is the Pico 2, or with
// `cyw43` the Pico 2 W, which fit no PSRAM and have no descriptor here. `build.rs` picks the same
// board from the same features to size the deploy window by its flash, and the check below the
// blocks holds the two picks to one board.

// The Raspberry Pi Pico 2.
#[cfg(all(target_os = "none", not(any(feature = "cyw43", feature = "named-board"))))]
#[path = "../../../../bsp/boards/raspberrypi-pico-2/rust/raspberrypi_pico_2_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(not(any(feature = "cyw43", feature = "named-board")))]
const BOARD: u16 = lamella_wire::product_model::PICO2;

// The Raspberry Pi Pico 2 W.
#[cfg(all(target_os = "none", feature = "cyw43", not(feature = "named-board")))]
#[path = "../../../../bsp/boards/raspberrypi-pico-2-w/rust/raspberrypi_pico_2_w_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(all(feature = "cyw43", not(feature = "named-board")))]
const BOARD: u16 = lamella_wire::product_model::PICO2_W;

// The Pimoroni Pico Plus 2.
#[cfg(all(target_os = "none", feature = "pico-plus-2"))]
#[path = "../../../../bsp/boards/pimoroni-pico-plus-2/rust/pimoroni_pico_plus_2_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "pico-plus-2")]
const BOARD: u16 = lamella_wire::product_model::PICO_PLUS_2;
#[cfg(all(target_os = "none", feature = "pico-plus-2"))]
use lamella_board_support::boards::pimoroni_pico_plus_2::BOARD as DESCRIPTOR;

// The Pimoroni Pico Plus 2 W.
#[cfg(all(target_os = "none", feature = "pico-plus-2-w"))]
#[path = "../../../../bsp/boards/pimoroni-pico-plus-2-w/rust/pimoroni_pico_plus_2_w_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "pico-plus-2-w")]
const BOARD: u16 = lamella_wire::product_model::PICO_PLUS_2_W;
#[cfg(all(target_os = "none", feature = "pico-plus-2-w"))]
use lamella_board_support::boards::pimoroni_pico_plus_2_w::BOARD as DESCRIPTOR;

// The Pimoroni Pico LiPo 2.
#[cfg(all(target_os = "none", feature = "pico-lipo-2"))]
#[path = "../../../../bsp/boards/pimoroni-pico-lipo-2/rust/pimoroni_pico_lipo_2_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "pico-lipo-2")]
const BOARD: u16 = lamella_wire::product_model::PICO_LIPO_2;
#[cfg(all(target_os = "none", feature = "pico-lipo-2"))]
use lamella_board_support::boards::pimoroni_pico_lipo_2::BOARD as DESCRIPTOR;

// The Pimoroni Pico LiPo 2 XL W.
#[cfg(all(target_os = "none", feature = "pico-lipo-2-xl-w"))]
#[path = "../../../../bsp/boards/pimoroni-pico-lipo-2-xl-w/rust/pimoroni_pico_lipo_2_xl_w_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "pico-lipo-2-xl-w")]
const BOARD: u16 = lamella_wire::product_model::PICO_LIPO_2_XL_W;
#[cfg(all(target_os = "none", feature = "pico-lipo-2-xl-w"))]
use lamella_board_support::boards::pimoroni_pico_lipo_2_xl_w::BOARD as DESCRIPTOR;

// The Adafruit Feather RP2350 with HSTX.
#[cfg(all(target_os = "none", feature = "feather-rp2350-hstx"))]
#[path = "../../../../bsp/boards/adafruit-feather-rp2350-hstx/rust/adafruit_feather_rp2350_hstx_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "feather-rp2350-hstx")]
const BOARD: u16 = lamella_wire::product_model::FEATHER_RP2350_HSTX;
#[cfg(all(target_os = "none", feature = "feather-rp2350-hstx"))]
use lamella_board_support::boards::adafruit_feather_rp2350_hstx::BOARD as DESCRIPTOR;

// The Adafruit Feather RP2350 with HSTX and PSRAM, run from the flash and the chip's SRAM.
#[cfg(all(target_os = "none", feature = "feather-rp2350-hstx-psram"))]
#[path = "../../../../bsp/boards/adafruit-feather-rp2350-hstx-psram/rust/adafruit_feather_rp2350_hstx_psram_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "feather-rp2350-hstx-psram")]
const BOARD: u16 = lamella_wire::product_model::FEATHER_RP2350_HSTX_PSRAM;
#[cfg(all(target_os = "none", feature = "feather-rp2350-hstx-psram"))]
use lamella_board_support::boards::adafruit_feather_rp2350_hstx_psram::BOARD as DESCRIPTOR;

// The Adafruit Metro RP2350.
#[cfg(all(target_os = "none", feature = "metro-rp2350"))]
#[path = "../../../../bsp/boards/adafruit-metro-rp2350/rust/adafruit_metro_rp2350_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "metro-rp2350")]
const BOARD: u16 = lamella_wire::product_model::METRO_RP2350;
#[cfg(all(target_os = "none", feature = "metro-rp2350"))]
use lamella_board_support::boards::adafruit_metro_rp2350::BOARD as DESCRIPTOR;

// The Adafruit Metro RP2350 with PSRAM, run from the flash and the chip's SRAM.
#[cfg(all(target_os = "none", feature = "metro-rp2350-psram"))]
#[path = "../../../../bsp/boards/adafruit-metro-rp2350-psram/rust/adafruit_metro_rp2350_psram_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "metro-rp2350-psram")]
const BOARD: u16 = lamella_wire::product_model::METRO_RP2350_PSRAM;
#[cfg(all(target_os = "none", feature = "metro-rp2350-psram"))]
use lamella_board_support::boards::adafruit_metro_rp2350_psram::BOARD as DESCRIPTOR;

// The SparkFun IoT RedBoard - RP2350, with no Wi-Fi: its radio is not on the lines the driver runs.
#[cfg(all(target_os = "none", feature = "iot-redboard-rp2350"))]
#[path = "../../../../bsp/boards/sparkfun-iot-redboard-rp2350/rust/sparkfun_iot_redboard_rp2350_bindings.rs"]
#[allow(dead_code)]
mod board_bindings;
#[cfg(feature = "iot-redboard-rp2350")]
const BOARD: u16 = lamella_wire::product_model::IOT_REDBOARD_RP2350;
#[cfg(all(target_os = "none", feature = "iot-redboard-rp2350"))]
use lamella_board_support::boards::sparkfun_iot_redboard_rp2350::BOARD as DESCRIPTOR;

// One board, whichever block picked it: the identity is the bindings' own model, and the flash
// `build.rs` sized the deploy window by is the bindings' flash. A block that paired one board's
// bindings with another's identity, or a build script that read another board's facts, stops the
// build here rather than shipping a board that announces itself wrongly or writes past its flash.
#[cfg(target_os = "none")]
const _: () = {
    assert!(BOARD == board_bindings::BOARD_MODEL, "the board block's identity is not its bindings' board");
    assert!(
        rp2350_flash::settings::FLASH_END - 0x1000_0000 == board_bindings::MEMORY_FLASH_SIZE as usize,
        "build.rs sized the deploy window by another board's flash than this firmware's bindings state"
    );
};

/// Drives the select of the board's PSRAM high, if the board fits a PSRAM, so that the PSRAM takes
/// none of the flash's commands for its own. The firmware's first act.
#[cfg(all(target_os = "none", feature = "named-board"))]
fn deselect_psram() {
    let mut registers = unsafe { lamella_board_support::registers::Mmio::new() };
    lamella_board_support::rp2350::deselect_psram(&DESCRIPTOR, &mut registers);
}

#[cfg(target_os = "none")]
#[path = "../../../../csp/rp2350/rust/rp2350_instances.rs"]
#[allow(dead_code)]
mod rp2350_instances;

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/bare_critical_section.rs"]
mod bare_critical_section;

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/pin_events.rs"]
mod pin_events;

#[cfg(target_os = "none")]
#[path = "../rp2350_pin_events.rs"]
mod rp2350_pin_events;

#[cfg(all(target_os = "none", feature = "usb"))]
#[path = "../../../lamella-serve-core/src/usb_transport.rs"]
mod usb_transport;

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/systick_clock.rs"]
mod systick_clock;

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/rp2350_clocks.rs"]
mod rp2350_clocks;

#[cfg(all(target_os = "none", feature = "usb"))]
#[path = "../rp2350_usb.rs"]
mod rp2350_usb;

#[cfg(all(target_os = "none", feature = "cyw43"))]
#[path = "../../../lamella-serve-core/src/rp2350_trng.rs"]
mod rp2350_trng;

#[cfg(all(feature = "tls-rustls", any(target_os = "none", test)))]
#[path = "../rp2350_tls_heap.rs"]
mod tls_heap;

#[cfg(all(target_os = "none", any(feature = "tls", feature = "tls-rustls")))]
#[path = "../../../lamella-serve-core/src/tls_clock.rs"]
mod tls_clock;

#[cfg(target_os = "none")]
#[path = "../../../../csp/rp2350/rust/rp2350_xosc_layout.rs"]
#[allow(dead_code)]
mod rp2350_xosc_layout;

#[cfg(target_os = "none")]
mod serve {
    extern crate alloc;
    use crate::BOARD;
    use crate::rp2350_flash::Rp2350Flash;
    use lamella_runner::carriers::{Carrier, CarrierSet, Windows};
    use lamella_runner::{Served, run_deployed_with, serve_one_deploy_with_residence};
    use lamella_wire::{Frame, FrameReader, Transport, TransportError, encode_frame};
    #[cfg(feature = "usb")]
    use crate::rp2350_usb;
    #[cfg(feature = "usb")]
    use crate::usb_transport::{self, UsbCarrier};

    unsafe extern "C" {
        /// The first byte past the statics (`memory-rp2350.x`), where the heap starts.
        static mut _sheap: u8;
        /// The stack's floor (`memory-rp2350.x`): where the heap ends, and the lowest address the
        /// stack may reach.
        static _stack_floor: u8;
    }

    /// The heap: every byte of RAM between the statics and the stack's floor, as the link laid it
    /// out. The firmware and the program share it. A reclaiming heap (lamella-heap, the O(1)
    /// segregated allocator), so dropped interpreter allocations return to it and a deployed
    /// infinite blink loop runs unbounded where a grow-only bump allocator would exhaust. The M33
    /// has the CAS the lock needs.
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

    #[cfg(not(feature = "tls-rustls"))]
    #[global_allocator]
    static ALLOCATOR: lamella_heap::LockedHeap = lamella_heap::LockedHeap::empty();

    #[cfg(feature = "tls-rustls")]
    #[global_allocator]
    static ALLOCATOR: crate::tls_heap::TlsHeap = crate::tls_heap::TlsHeap::empty();

    #[cfg(feature = "tls-rustls")]
    fn tls_buffer(capacity: usize) -> Option<alloc::vec::Vec<u8>> {
        let bytes = ALLOCATOR.allocate_buffer(capacity)?;
        // The global allocator supplies a unique, uninitialized byte
        // array of exactly this capacity. It identifies its owning heap
        // by address on resize or drop, regardless of the current scope.
        Some(unsafe { alloc::vec::Vec::from_raw_parts(bytes.as_ptr(), 0, capacity) })
    }

    /// The heap's bytes beyond SRAM: the PSRAM a board adds at boot, else 0.
    static HEAP_BEYOND_SRAM: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

    /// The board's PSRAM, as its descriptor states it, brought up at the final clk_sys, proven and
    /// wiped, then handed to the heap, for requests that do not fit in SRAM. The rustls build
    /// keeps its start for the TLS engine's record and certificate buffers.
    /// The boot report names both ranges or explains why PSRAM is unavailable.
    ///
    /// It runs before the clock starts folding SysTick, because the wipe holds the core for longer
    /// than one SysTick wrap with nothing reading the clock, which would lose wraps from its time base.
    #[cfg(feature = "psram-heap")]
    fn attach_psram(clk_sys_hz: Option<u32>) {
        let (start, bytes) = heap();
        let sram = alloc::format!(
            "SRAM {:#010x}..{:#010x} ({} KB)",
            start as usize,
            start as usize + bytes,
            bytes / 1024
        );
        let Some(psram) = crate::DESCRIPTOR.psram else {
            say_psram(&alloc::format!("[lamella] RAM: {sram}"));
            return;
        };
        let Some(clk_sys_hz) = clk_sys_hz else {
            say_psram(&alloc::format!("[lamella] RAM: {sram}; PSRAM not used: clk_sys runs at no known rate"));
            return;
        };
        let salt = read_register(SYST_CVR);
        let started = cycles();
        let up = critical_section::with(|_| unsafe {
            lamella_board_support::rp2350::psram_bring_up(&psram, clk_sys_hz, salt)
        });
        let up_ms = elapsed_ms(started, clk_sys_hz);
        let window = match up {
            Ok(window) => window,
            Err(fault) => {
                say_psram(&alloc::format!("[lamella] RAM: {sram}; PSRAM not used: {fault:?}"));
                return;
            }
        };
        #[cfg(feature = "psram-full-walk")]
        {
            let started = cycles();
            let walked = unsafe {
                lamella_psram_qspi::proof::full_walk(&mut lamella_psram_qspi::rp2350::Mmio, &window, !salt)
            };
            let walk_ms = elapsed_ms(started, clk_sys_hz);
            match walked {
                Ok(()) => say_psram(&alloc::format!(
                    "[lamella] PSRAM full walk: every word of {} KB under both patterns, through both views, in {walk_ms} ms: PASS",
                    window.bytes / 1024
                )),
                Err(mismatch) => {
                    say_psram(&alloc::format!(
                        "[lamella] RAM: {sram}; PSRAM not used: the full walk failed after {walk_ms} ms: {mismatch:?}"
                    ));
                    return;
                }
            }
        }
        if !unsafe { ALLOCATOR.add_region(window.base as *mut u8, window.bytes) } {
            say_psram(&alloc::format!("[lamella] RAM: {sram}; PSRAM not used: the heap takes no more regions"));
            return;
        }
        HEAP_BEYOND_SRAM.store(window.bytes, core::sync::atomic::Ordering::Relaxed);
        say_psram(&alloc::format!(
            "[lamella] RAM: {sram}; PSRAM {:#010x}..{:#010x} ({} KB, {}, vendor {:#04x}, good die {:#04x}), proven and wiped in {up_ms} ms",
            window.base,
            window.base + window.bytes,
            window.bytes / 1024,
            psram.part.name,
            window.id.vendor,
            window.id.kgd
        ));
    }

    /// One line of the PSRAM's boot report: said on the UART and, in a `psram-full-walk` flight
    /// build, also kept in RAM, where a probe reads it on a board whose UART is not wired.
    #[cfg(feature = "psram-heap")]
    fn say_psram(line: &str) {
        narrate(line);
        #[cfg(feature = "psram-full-walk")]
        flight_report::push(line);
    }

    /// The flight build's copy of the PSRAM's boot report, for a probe to read.
    #[cfg(feature = "psram-full-walk")]
    mod flight_report {
        use core::sync::atomic::{AtomicUsize, Ordering};

        /// The report's lines, each ended by CR LF, in ASCII, zero past its end: read it through
        /// the board's probe at this symbol's address.
        #[unsafe(no_mangle)]
        static mut LAMELLA_PSRAM_REPORT: [u8; 1024] = [0; 1024];
        static LEN: AtomicUsize = AtomicUsize::new(0);

        /// Appends one line, cut off at the buffer's end.
        pub fn push(line: &str) {
            let buf = unsafe { &mut *core::ptr::addr_of_mut!(LAMELLA_PSRAM_REPORT) };
            let mut at = LEN.load(Ordering::Relaxed);
            for &byte in line.as_bytes().iter().chain(b"\r\n") {
                if at >= buf.len() {
                    break;
                }
                buf[at] = byte;
                at += 1;
            }
            LEN.store(at, Ordering::Relaxed);
        }
    }

    /// The core's cycle counter (DWT CYCCNT), started on first use. 32 bits at clk_sys: it times
    /// anything under 28 s at 150 MHz.
    #[cfg(feature = "psram-heap")]
    fn cycles() -> u32 {
        const DEMCR: usize = 0xe000_edfc;
        const DEMCR_TRCENA: u32 = 1 << 24;
        const DWT_CTRL: usize = 0xe000_1000;
        const DWT_CTRL_CYCCNTENA: u32 = 1;
        const DWT_CYCCNT: usize = 0xe000_1004;
        write_register(DEMCR, read_register(DEMCR) | DEMCR_TRCENA);
        write_register(DWT_CTRL, read_register(DWT_CTRL) | DWT_CTRL_CYCCNTENA);
        read_register(DWT_CYCCNT)
    }

    /// Milliseconds since the cycle count `started`, at clk_sys `clk_sys_hz`.
    #[cfg(feature = "psram-heap")]
    fn elapsed_ms(started: u32, clk_sys_hz: u32) -> u64 {
        u64::from(cycles().wrapping_sub(started)) * 1000 / u64::from(clk_sys_hz)
    }

    /// A firmware-level abort (an OOM, a HardFault) must not brick a deployed board: stamp the
    /// recovery flag and reset, so the next boot waits for the host rather than re-running the app that
    /// aborted. (A safe interpreted app's own trap does NOT reach here -- run_deployed returns
    /// it cleanly.)
    #[panic_handler]
    fn panic(info: &core::panic::PanicInfo) -> ! {
        let _ = core::fmt::Write::write_fmt(
            &mut UartWriter,
            format_args!(
                "[lamella] FIRMWARE ABORT: {info}\r\n[lamella] heap: {} of {} bytes carved, {} live\r\n",
                ALLOCATOR.carved_lockfree(),
                heap().1 + HEAP_BEYOND_SRAM.load(core::sync::atomic::Ordering::Relaxed),
                ALLOCATOR.live_lockfree()
            ),
        );
        reset_to_serve()
    }

    fn write_register(address: usize, value: u32) {
        unsafe { core::ptr::write_volatile(address as *mut u32, value) };
    }

    fn read_register(address: usize) -> u32 {
        unsafe { core::ptr::read_volatile(address as *const u32) }
    }

    /// The part's own registers, for the TRNG driver.
    #[cfg(feature = "cyw43")]
    struct Part;

    #[cfg(feature = "cyw43")]
    impl crate::rp2350_trng::Registers for Part {
        fn read(&mut self, address: usize) -> u32 {
            read_register(address)
        }
        fn write(&mut self, address: usize, value: u32) {
            write_register(address, value);
        }
    }

    /// Takes the TRNG out of reset and configures it. Calling it again is harmless, so every
    /// evaluation does.
    #[cfg(feature = "cyw43")]
    fn trng_start() -> bool {
        crate::rp2350_trng::start(
            &mut Part,
            chip::RESETS_BASE as usize,
            chip::RESETS_CLR_BASE as usize,
            chip::TRNG_RESET_MASK,
            chip::TRNG_BASE as usize,
        )
    }

    /// Fills `buffer` from the TRNG: the TLS engine's entropy source. `false` when it could not, so a TLS
    /// configuration fails loudly rather than run on weak keys.
    #[cfg(feature = "cyw43")]
    fn trng_fill(buffer: &mut [u8]) -> bool {
        crate::rp2350_trng::fill(&mut Part, chip::TRNG_BASE as usize, buffer, &mut || clock::now_ms())
    }

    /// Starts the TRNG and fills `buffer` from it: the random numbers of the radio and of the network
    /// stack over it. `false` when the TRNG gave none.
    #[cfg(feature = "cyw43")]
    fn network_random(buffer: &mut [u8]) -> bool {
        trng_start() && trng_fill(buffer)
    }

    use crate::board_bindings as board;
    use crate::rp2350_clocks;
    use crate::rp2350_instances as chip;

    // --- RP2350 crystal oscillator + peripheral clock. The board's XOSC is 12 MHz; clk_peri is
    //     pointed straight at it (no PLL) so the UART divisor is exact -- and stays exact when
    //     the usb build moves clk_sys onto PLL_SYS. Instance bases and the per-board facts are
    //     generated constants; block offsets and composed words stay in this file. ---
    const XOSC_CTRL: usize = chip::XOSC_BASE as usize;
    const XOSC_STATUS: usize = chip::XOSC_BASE as usize + 0x4;
    const XOSC_STARTUP: usize = chip::XOSC_BASE as usize + 0xc;
    const XOSC_CTRL_ENABLE_1_15MHZ: u32 = 0x00fa_baa0;
    const XOSC_STARTUP_DELAY: u32 = crate::rp2350_xosc_layout::STARTUP_DELAY_RESET;
    const XOSC_STABLE: u32 = 1 << 31;
    const CLK_PERI_CTRL: usize = chip::CLOCKS_BASE as usize + 0x48;
    const CLK_PERI_ENABLE: u32 = 1 << 11;
    const CLK_PERI_AUXSRC_XOSC: u32 = 4 << 5;

    // RESETS: the atomic-clear alias + RESET_DONE compose from the instance bases; the
    // combined uart0+pads_bank0+io_bank0 release word is the board binding's reset mask.
    const RESETS_CLR: usize = chip::RESETS_CLR_BASE as usize;
    const RESETS_DONE: usize = chip::RESETS_BASE as usize + 0x8;
    const RESET_UART0_PADS_IO: u32 = board::UART0_RESET_MASK;

    // IO_BANK0: the binding's resolved per-pin CTRL addresses (GP0 = UART0 TX, GP1 = RX --
    // the Raspberry Pi Debug Probe's UART, bridged to the host COM port) and its function
    // select. The per-pin PADS_BANK0 registers come from the binding too: RP2350 pads reset
    // isolated, so each bound pin's pad register is part of the board binding. The pad words
    // stay in this file (ISO bit 8 clear de-isolates; RX adds IE, bit 6).
    const IO_BANK0_GPIO0_CTRL: usize = board::UART0_IO_TX_CTRL as usize;
    const IO_BANK0_GPIO1_CTRL: usize = board::UART0_IO_RX_CTRL as usize;
    const GPIO_FUNCSEL_UART: u32 = board::UART0_FUNCSEL;
    const PADS_BANK0_GPIO0: usize = board::UART0_PADS_TX as usize;
    const PADS_BANK0_GPIO1: usize = board::UART0_PADS_RX as usize;
    const PAD_TX: u32 = 0x04;
    const PAD_RX_IE: u32 = 0x40;

    // UART0 = PL011 at the binding's base.
    const UART0: usize = board::UART0_BASE as usize;
    const UART_DR: usize = UART0 + 0x00;
    const UART_FR: usize = UART0 + 0x18;
    const UART_IBRD: usize = UART0 + 0x24;
    const UART_FBRD: usize = UART0 + 0x28;
    const UART_LCR_H: usize = UART0 + 0x2c;
    const UART_CR: usize = UART0 + 0x30;
    const FR_TXFF: u32 = 1 << 5;
    const FR_RXFE: u32 = 1 << 4;
    const FR_BUSY: u32 = 1 << 3;
    // 115200 at clk_peri = 12 MHz: 12e6 / (16*115200) = 6.51 -> IBRD 6, FBRD round(.51*64)=33.
    // Generated: the board declares this debug-probe UART as a second carrier paired with its
    // pll-150-48 clock plan, so the divisor pair lives in its board.toml and the generator
    // derives it.
    const IBRD_115200: u32 = board::UART0_IBRD_115200_PLL_150_48;
    const FBRD_115200: u32 = board::UART0_FBRD_115200_PLL_150_48;
    const LCR_H_8N1_FIFO: u32 = 0x70; // WLEN 8-bit (0b11 << 5) | FEN (1 << 4)
    const CR_ENABLE: u32 = 0x301; // UARTEN (1<<0) | TXE (1<<8) | RXE (1<<9)

    /// Point the vector table at the flash base so faults reach `fault` (the bootrom does not
    /// guarantee VTOR).
    const SCB_VTOR: usize = 0xe000_ed08;

    fn clocks_uart_init() {
        // XOSC up.
        write_register(XOSC_STARTUP, XOSC_STARTUP_DELAY);
        write_register(XOSC_CTRL, XOSC_CTRL_ENABLE_1_15MHZ);
        while read_register(XOSC_STATUS) & XOSC_STABLE == 0 {}
        // clk_peri from the XOSC (12 MHz), enabled.
        write_register(CLK_PERI_CTRL, CLK_PERI_ENABLE | CLK_PERI_AUXSRC_XOSC);
        // Un-reset the GPIO mux, pads, and UART0 (the binding's composed word); wait for
        // all three.
        let mask = RESET_UART0_PADS_IO;
        write_register(RESETS_CLR, mask);
        while read_register(RESETS_DONE) & mask != mask {}
        // Route GP0/GP1 to UART0 and de-isolate the pads.
        write_register(IO_BANK0_GPIO0_CTRL, GPIO_FUNCSEL_UART);
        write_register(IO_BANK0_GPIO1_CTRL, GPIO_FUNCSEL_UART);
        write_register(PADS_BANK0_GPIO0, PAD_TX);
        write_register(PADS_BANK0_GPIO1, PAD_RX_IE);
        // PL011 115200 8N1, FIFOs on, TX+RX+UART enabled.
        write_register(UART_IBRD, IBRD_115200);
        write_register(UART_FBRD, FBRD_115200);
        write_register(UART_LCR_H, LCR_H_8N1_FIFO);
        write_register(UART_CR, CR_ENABLE);
    }

    fn uart_tx(byte: u8) {
        while read_register(UART_FR) & FR_TXFF != 0 {}
        write_register(UART_DR, u32::from(byte));
    }

    /// A `core::fmt` sink straight onto the UART, allocating nothing -- which is what lets the
    /// panic handler print its reason even when the panic is an allocation failure. (An
    /// `alloc::format!` there would re-enter the allocator that just refused.)
    ///
    /// The FIFO wait is bounded, unlike [`uart_tx`]: this runs on paths that may precede
    /// `clocks_uart_init` (an early panic), and an unconfigured PL011 never clears TXFF -- an
    /// unbounded spin there would hang the board in the handler whose job is to reset it.
    struct UartWriter;

    impl core::fmt::Write for UartWriter {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            for byte in text.bytes() {
                let mut patience = 100_000;
                while read_register(UART_FR) & FR_TXFF != 0 && patience != 0 {
                    patience -= 1;
                }
                write_register(UART_DR, u32::from(byte));
            }
            Ok(())
        }
    }

    /// The `arena-trace` debugging aid, installed as the console tap: each console line goes to the
    /// UART too, ended by the heap's carved, live and free-listed bytes at that moment.
    #[cfg(feature = "arena-trace")]
    fn arena_trace(units: &[u16]) {
        for &unit in units {
            if unit == u16::from(b'\n') {
                let _ = core::fmt::Write::write_fmt(
                    &mut UartWriter,
                    format_args!(
                        " [arena: {} carved, {} live, {} free-listed]\r\n",
                        ALLOCATOR.carved_lockfree(),
                        ALLOCATOR.live_lockfree(),
                        ALLOCATOR.free_list_bytes()
                    ),
                );
            } else if unit != u16::from(b'\r') {
                uart_tx(if unit < 0x80 { unit as u8 } else { b'?' });
            }
        }
    }

    /// Say one line on the UART outside the frame protocol -- the boot path's own voice, for the
    /// moments a framed reply cannot serve: before the transport exists, and from the panic
    /// handler. A host's frame reader resynchronizes on the SYNC magic, so plain text between
    /// frames is discarded rather than mistaken for one.
    fn narrate(text: &str) {
        let _ = core::fmt::Write::write_fmt(&mut UartWriter, format_args!("{text}\r\n"));
    }

    /// Wait for the PL011 to finish shifting out what is queued. The TX FIFO is 32 bytes deep and
    /// `SYSRESETREQ` truncates it mid-character, so a reset that follows narration drains first or
    /// the last line the board says is the one nobody reads. Bounded for the same reason as
    /// [`narrate`].
    fn uart_drain() {
        let mut patience = 1_000_000;
        while read_register(UART_FR) & FR_BUSY != 0 && patience != 0 {
            patience -= 1;
        }
    }

    /// Cortex-M SysTick, free-running on the processor clock: the transport's partial-frame
    /// idle clock. The base build keeps the boot clock (~12 MHz; the full 24-bit reload wraps
    /// ~1.4 s); the usb build runs at 150 MHz and reloads clk_sys/16 so one wrap is 1/16 s.
    const SYST_CSR: usize = 0xe000_e010;
    const SYST_RVR: usize = 0xe000_e014;
    const SYST_CVR: usize = 0xe000_e018;
    const SYST_COUNTFLAG: u32 = 1 << 16;

    fn systick_start(reload: u32) {
        write_register(SYST_RVR, reload);
        write_register(SYST_CVR, 0);
        write_register(SYST_CSR, 0b101); // ENABLE | CLKSOURCE = processor
    }

    /// SysTick wraps of mid-frame silence before a partial frame is dropped -- ~3-4 s in both
    /// builds (the wrap period differs; see `systick_start`).
    #[cfg(not(feature = "usb"))]
    const IDLE_WRAP_LIMIT: u32 = 3;
    #[cfg(feature = "usb")]
    const IDLE_WRAP_LIMIT: u32 = 48;

    /// The lamella-wire byte carrier over UART0: `send` writes an encoded frame; `poll`
    /// drains the PL011 RX FIFO (32 bytes) into the frame reader -- big enough that a command
    /// never overruns between the command and debug loops' polls. A partial frame is dropped
    /// after seconds of line silence (SysTick-clocked) so a host abort cannot wedge the target.
    struct UartTransport {
        reader: FrameReader,
        pending: bool,
        idle_wraps: u32,
    }

    impl UartTransport {
        fn new() -> Self {
            Self { reader: FrameReader::new(), pending: false, idle_wraps: 0 }
        }
    }

    impl Transport for UartTransport {
        /// One 256-byte chunk and the header ahead of it. This carrier has no receive ring: the serve
        /// loop reads the UART's FIFO as each byte lands, so no buffer bounds a frame for it to state,
        /// and it states the frame a host sends a serial carrier that declares nothing.
        fn max_inbound_payload(&self) -> Option<usize> {
            Some(256 + lamella_wire::msg::CHUNK_HEADER_LEN)
        }

        fn send(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), TransportError> {
            for byte in encode_frame(msg_type, seq, payload).ok_or(TransportError::PayloadTooLarge)? {
                uart_tx(byte);
            }
            Ok(())
        }

        fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
            let mut received = false;
            #[cfg(feature = "cyw43")]
            {
                // SAFETY: as `HeldBytes`'.
                let (held, len) = unsafe { &mut *HELD.0.get() };
                if *len > 0 {
                    self.reader.push(&held[..*len]);
                    *len = 0;
                    received = true;
                }
            }
            while read_register(UART_FR) & FR_RXFE == 0 {
                let byte = read_register(UART_DR) as u8;
                self.reader.push(&[byte]);
                received = true;
            }
            let wrapped = read_register(SYST_CSR) & SYST_COUNTFLAG != 0;
            if received {
                self.pending = true;
                self.idle_wraps = 0;
            } else if self.pending && wrapped {
                self.idle_wraps += 1;
                if self.idle_wraps >= IDLE_WRAP_LIMIT {
                    self.reader = FrameReader::new();
                    self.pending = false;
                    self.idle_wraps = 0;
                }
            }
            let frame = self.reader.next_frame();
            if frame.is_some() {
                self.pending = false;
                self.idle_wraps = 0;
            }
            Ok(frame)
        }
    }

    /// The most bytes [`HELD`] keeps: more than one request's frame, a 256-byte chunk with its header
    /// and framing, and a host sends one request at a time.
    #[cfg(feature = "cyw43")]
    const HELD_MAX: usize = 512;

    /// Bytes the UART received while the serve loop was kept from its carrier by a program's end --
    /// the radio's leave may take a quarter of a second -- which the carrier reads before its queue.
    /// An image with no radio has no such wait, and no such bytes.
    #[cfg(feature = "cyw43")]
    struct HeldBytes(core::cell::UnsafeCell<([u8; HELD_MAX], usize)>);

    // SAFETY: one core, and no interrupt handler reaches it; the serve loop's thread is the only one
    // that reads or writes it, and each access is a whole read of the queue or a whole take.
    #[cfg(feature = "cyw43")]
    unsafe impl Sync for HeldBytes {}

    #[cfg(feature = "cyw43")]
    static HELD: HeldBytes = HeldBytes(core::cell::UnsafeCell::new(([0; HELD_MAX], 0)));

    /// Moves what the UART's receive queue holds into [`HELD`] while it has room: the firmware's own
    /// step through a wait that keeps the serve loop from the carrier.
    #[cfg(feature = "cyw43")]
    fn hold_received() {
        // SAFETY: as `HeldBytes`'.
        let (held, len) = unsafe { &mut *HELD.0.get() };
        while *len < HELD_MAX && read_register(UART_FR) & FR_RXFE == 0 {
            held[*len] = read_register(UART_DR) as u8;
            *len += 1;
        }
    }

    /// Retained across a warm reset (.noinit, not zeroed by startup): a panic or fault stamps
    /// FAULT_MAGIC here and resets, and the next boot reads it to wait for the host instead of
    /// re-running a deployed app that aborted. Cold-boot garbage almost never equals the magic.
    #[unsafe(link_section = ".noinit")]
    static mut BOOT_FLAG: u32 = 0;
    const FAULT_MAGIC: u32 = 0xB007_5E11;
    #[cfg(not(feature = "usb"))]
    const SCB_AIRCR: usize = 0xe000_ed0c;
    #[cfg(not(feature = "usb"))]
    const AIRCR_SYSRESETREQ: u32 = 0x05fa_0004; // VECTKEY 0x05FA | SYSRESETREQ (bit 2)

    fn reset_to_serve() -> ! {
        unsafe { core::ptr::write_volatile(&raw mut BOOT_FLAG, FAULT_MAGIC) };
        uart_drain();
        system_reset()
    }

    /// A clean self-reset into the boot-run path (the host's EXEC of the deployed artifact): clear
    /// the recovery flag so the reboot runs the freshly deployed image (rather than waiting for
    /// the host), then reset ([`system_reset`]). The EXEC_ACK was flushed before this, so nothing
    /// is pending on the wire.
    fn reset_to_run() -> ! {
        unsafe { core::ptr::write_volatile(&raw mut BOOT_FLAG, 0) };
        uart_drain();
        system_reset()
    }

    /// Resets the processors with SYSRESETREQ, which keeps `.noinit` and so [`BOOT_FLAG`]. With USB
    /// the board first leaves the bus for long enough that the host sees it go
    /// (`rp2350_usb::detach_and_reset`): the reset restarts only the processors, and the USB
    /// controller would keep its pull-up through it.
    fn system_reset() -> ! {
        #[cfg(feature = "cyw43")]
        lamella_wifi_rp2350::lower_power_line();
        #[cfg(feature = "usb")]
        rp2350_usb::detach_and_reset();
        #[cfg(not(feature = "usb"))]
        {
            write_register(SCB_AIRCR, AIRCR_SYSRESETREQ);
            loop {}
        }
    }

    /// Any exception or fault vector lands here: the next boot comes back up waiting for the host.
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
        reset_to_serve()
    }

    static TICKS_PER_MS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

    #[cfg(feature = "resident-corlib")]
    static CORLIB: &[u8] = include_bytes!(env!("LAMELLA_CORLIB_IMAGE"));

    /// The corlib a deployed PE resolves against, or `None` on a build that carries none (which
    /// then takes baked images only). Reached through the board's
    /// [`lamella_runner::FlashSink`], so the boot-run and debug-attach paths cannot disagree
    /// about what this firmware holds.
    pub(crate) fn resident_corlib() -> Option<&'static [u8]> {
        #[cfg(feature = "resident-corlib")]
        {
            Some(CORLIB)
        }
        #[cfg(not(feature = "resident-corlib"))]
        {
            None
        }
    }

    /// Say why the boot path produced no app run, on both voices this board has: the wire's own
    /// terminal event at seq 0 -- the boot path answers no request, so there is no seq to reply to
    /// -- and a plain UART line for a host watching the port rather than speaking the protocol.
    /// The stop carries the runtime's fatal stop, exit 1: nothing the deployed program chose ran to
    /// a value.
    ///
    /// The reason goes on the error stream and the stop event carries the exit code, because a stop
    /// event has no output tail: a host that read the reason out of the terminal frame would stop
    /// receiving it and would not fail -- it would simply see a board that said nothing.
    fn report(transport: &mut impl Transport, reason: &str) {
        use lamella_runner::debug;
        narrate(&alloc::format!("[lamella] {reason}"));
        let mut output = alloc::vec![debug::output::STDERR, 0u8];
        output.extend_from_slice(reason.as_bytes());
        let _ = transport.send(debug::EVT_OUTPUT, 0, &output);
        let mut stopped = alloc::vec![debug::reason::TRAP];
        stopped.extend_from_slice(&0u32.to_le_bytes());
        stopped.extend_from_slice(&0u32.to_le_bytes());
        stopped.extend_from_slice(&lamella_cil_runtime::exit_code::FATAL_STOP.to_le_bytes());
        stopped.push(0);
        let _ = transport.send(debug::EVT_STOPPED, 0, &stopped);
    }

    pub(crate) use crate::systick_clock as clock;

    /// Installs the board seams on a fresh evaluation `Vm` (the runner's `_with` hook). Every
    /// build gets the board's clock. A cyw43 build also makes the radio's controller on the first
    /// evaluation and applies the board's stored start setting at every evaluation's start, which
    /// powers the radio only when a network joins in the background, and wires a smoltcp NetBackend
    /// over the radio's ethernet data channel that lends the radio to the program's Wi-Fi classes --
    /// whatever the radio is doing, off included -- plus the TLS engine in a `tls` build.
    fn configure_vm(vm: &mut lamella_cil_runtime::Vm) {
        vm.set_clock(clock::now_ms, clock::sleep_ms);
        vm.set_pin_event_source(crate::rp2350_pin_events::source_for_a_new_program());
        #[cfg(feature = "arena-trace")]
        vm.set_console_tap(arena_trace);
        #[cfg(feature = "cyw43")]
        {
            let ticks = TICKS_PER_MS.load(core::sync::atomic::Ordering::Relaxed);
            let board = lamella_wifi_rp2350::Board {
                clk_sys_hz: ticks.saturating_mul(1000),
                now_us: clock::now_us,
                now_ms: clock::now_ms,
                fill_random: network_random,
                records: alloc::boxed::Box::new(crate::rp2350_flash::SettingsStore::new()),
            };
            // SAFETY: this firmware runs one program at a time, on one core, and the program before
            // this one was dropped together with the network it held.
            unsafe { lamella_wifi_rp2350::program_start(board) };
            // SAFETY: as above.
            let Some(network) = (unsafe { lamella_wifi_rp2350::program_network(50) }) else { return };
            vm.set_net_backend(network);
            #[cfg(any(feature = "tls", feature = "tls-rustls"))]
            attach_tls(vm);
        }
        #[cfg(not(feature = "cyw43"))]
        let _ = vm;
    }

    /// The radio's part of a program's end: the board leaves the network and powers the radio off,
    /// unless the Lamella Link reaches the board over the network, which the board must then stay on
    /// to be given its next program. What the UART receives meanwhile is held for its carrier. A
    /// build without the radio has nothing to do.
    fn radio_at_program_end(transport: &CarrierSet<'_, '_>) {
        #[cfg(feature = "cyw43")]
        if !transport.serves_over_network() {
            // SAFETY: this firmware runs one program at a time, on one core, and the program that
            // ended was dropped together with the network it held. `hold_received` reads the UART.
            unsafe { lamella_wifi_rp2350::program_end(&mut hold_received) };
        }
        #[cfg(not(feature = "cyw43"))]
        let _ = transport;
    }

    /// The TLS engine's wall clock: the managed clock's last set, mirrored.
    #[cfg(any(feature = "tls", feature = "tls-rustls"))]
    static TLS_CLOCK: crate::tls_clock::Mirror = crate::tls_clock::Mirror::new();

    /// The runtime's wall-clock sink: every set of the managed clock, recorded in [`TLS_CLOCK`].
    #[cfg(any(feature = "tls", feature = "tls-rustls"))]
    fn tls_clock_set(state: Option<i64>) {
        TLS_CLOCK.set(state, clock::now_ms());
    }

    /// The TLS engine's time source: [`TLS_CLOCK`], advanced to now.
    #[cfg(any(feature = "tls", feature = "tls-rustls"))]
    fn tls_clock_now() -> u64 {
        TLS_CLOCK.unix_seconds(clock::now_ms())
    }

    /// Installs the on-device TLS engine on a fresh evaluation `Vm`: mbedTLS behind the runtime's TLS
    /// seam, its entropy from the TRNG, its wall clock mirrored from the managed one, and in a
    /// `system-roots` build the bundled CA store, so a session can verify the public web's chains.
    ///
    /// The board has no battery-backed clock. Until a program sets the managed clock, by an SNTP
    /// sync or `SystemClock.Seed`, the engine reads the time as never set and, by the adaptive
    /// default, tolerates a certificate's validity dates and records that it did. From the first set
    /// on, every session checks them in full.
    #[cfg(all(feature = "tls", not(feature = "tls-rustls")))]
    fn attach_tls(vm: &mut lamella_cil_runtime::Vm) {
        lamella_tls_mbedtls::set_entropy_source(trng_fill);
        vm.set_wall_clock_sink(tls_clock_set);
        lamella_tls_mbedtls::set_time_source(tls_clock_now);
        #[cfg(feature = "system-roots")]
        lamella_tls_mbedtls::set_system_roots(|issuer, index| lamella_tls_roots::roots_for_issuer(issuer).nth(index));
        vm.set_tls_backend(alloc::boxed::Box::new(lamella_tls_mbedtls::MbedTlsDevice::new()));
    }

    /// The rustls client needs a proven record store. Require a set wall
    /// clock for certificate trust and never substitute a network seed for
    /// a failed entropy draw.
    #[cfg(feature = "tls-rustls")]
    fn attach_tls(vm: &mut lamella_cil_runtime::Vm) {
        use lamella_tls_rustls::{Device, ExchangeStack, RustlsDevice};
        static DEVICE: Device =
            Device::new(trng_fill, ExchangeStack::Lent(crate::tls_heap::lend_exchange_stack));
        if !ALLOCATOR.ready() {
            #[cfg(feature = "psram-heap")]
            narrate("[lamella] TLS unavailable because PSRAM is unavailable");
            #[cfg(not(feature = "psram-heap"))]
            narrate("[lamella] TLS unavailable because the heap has no room to keep for it");
            return;
        }
        vm.set_wall_clock_sink(tls_clock_set);
        let mut client = RustlsDevice::with_allocator(
            &DEVICE, tls_clock_now, |area| ALLOCATOR.select(area), tls_buffer,
        );
        #[cfg(not(feature = "psram-heap"))]
        client.set_record_queues(crate::tls_heap::SRAM_QUEUES);
        client.set_system_roots(|issuer, index| lamella_tls_roots::roots_for_issuer(issuer).nth(index));
        vm.set_tls_backend(alloc::boxed::Box::new(client));
    }

    /// The post-startup entry (`startup::reset` has zeroed .bss and copied .data).
    #[unsafe(no_mangle)]
    pub extern "C" fn lamella_main() -> ! {
        #[cfg(feature = "named-board")]
        crate::deselect_psram();
        write_register(SCB_VTOR, 0x1000_0000);
        guard_stack();
        let (start, bytes) = heap();
        #[cfg(not(all(feature = "tls-rustls", not(feature = "psram-heap"))))]
        unsafe {
            ALLOCATOR.init(start, bytes);
        }
        // A board without PSRAM keeps the end of its SRAM heap for the rustls client.
        #[cfg(all(feature = "tls-rustls", not(feature = "psram-heap")))]
        unsafe {
            ALLOCATOR.init_without_psram(start, bytes);
        }
        #[cfg(feature = "usb")]
        rp2350_usb::detach_at_boot();
        #[cfg(feature = "cyw43")]
        lamella_wifi_rp2350::power_off_at_start();
        clocks_uart_init();
        crate::rp2350_pin_events::init();

        #[cfg(feature = "usb")]
        let clocked = rp2350_usb::clocks_init();
        #[cfg(feature = "usb")]
        systick_start(if clocked { rp2350_usb::CLK_SYS_HZ / 16 } else { 0x00ff_ffff });
        #[cfg(not(feature = "usb"))]
        systick_start(0x00ff_ffff);

        const RP2350_DPIDR: u32 = 0x4c01_3477;
        const SYSINFO_CHIP_ID: usize = 0x4000_0000;
        lamella_runner::set_board_identity(BOARD, RP2350_DPIDR, read_register(SYSINFO_CHIP_ID));

        {
            let tree = rp2350_clocks::read_tree(
                chip::CLOCKS_BASE as usize,
                chip::PLL_SYS_BASE as usize,
                chip::PLL_USB_BASE as usize,
            );
            let clk_sys_hz = rp2350_clocks::clk_sys_hz_from(&tree, board::XOSC_HZ_PLL_150_48);
            #[cfg(feature = "psram-heap")]
            attach_psram(clk_sys_hz);
            match clk_sys_hz {
                Some(clk_sys_hz) => {
                    TICKS_PER_MS.store(clk_sys_hz / 1000, core::sync::atomic::Ordering::Relaxed);
                    clock::install(clk_sys_hz);
                }
                None => {
                    narrate(&alloc::format!(
                        "[lamella] no clock: clk_sys runs from {}, whose rate is not derivable",
                        rp2350_clocks::clk_sys_source_name(&tree)
                    ));
                }
            }
        }

        let recovered = unsafe {
            let flag = core::ptr::read_volatile(&raw const BOOT_FLAG);
            core::ptr::write_volatile(&raw mut BOOT_FLAG, 0);
            flag == FAULT_MAGIC
        };

        let mut flash = Rp2350Flash::new();

        #[cfg(feature = "usb")]
        const USB_PRODUCT: &str = lamella_wire::link_product_string!(BOARD);
        #[cfg(feature = "usb")]
        let usb_alloc = if clocked { Some(rp2350_usb::UsbBus::new()) } else { None };
        #[cfg(feature = "usb")]
        let mut usb_link = usb_alloc.as_ref().map(|alloc| {
            usb_transport::build_device(alloc, USB_PRODUCT, rp2350_usb::serial_number())
        });

        let artifact = lamella_runner::FlashSink::image_slice(&flash);
        let deployed = matches!(artifact.get(..2), Some(b"LM") | Some(b"MZ"));
        #[cfg(feature = "usb")]
        if recovered || deployed {
            if let Some((class, dev)) = usb_link.as_mut() {
                let wrap_budget: u32 = if clocked { 32 } else { 2 };
                let mut wraps = 0;
                while dev.state() != usb_device::device::UsbDeviceState::Configured
                    && wraps < wrap_budget
                {
                    let _ = dev.poll(&mut [class]);
                    if read_register(SYST_CSR) & SYST_COUNTFLAG != 0 {
                        wraps += 1;
                    }
                }
            }
        }

        let mut uart_carrier = UartTransport::new();
        #[cfg(feature = "usb")]
        let mut usb_carrier = usb_link.as_mut().map(|(class, dev)| UsbCarrier::new(dev, class));
        let mut carriers = alloc::vec::Vec::new();
        carriers.push(Carrier::physical(&mut uart_carrier));
        #[cfg(feature = "usb")]
        if let Some(usb) = usb_carrier.as_mut() {
            carriers.push(Carrier::physical(usb));
        }
        let mut transport =
            CarrierSet::new(&mut carriers, crate::systick_clock::now_ms, Windows::default())
                .expect("the UART carrier is always present");

        if recovered || deployed {
            if recovered {
                report(
                    &mut transport,
                    "the last run ABORTED THE FIRMWARE (out of memory or a fault); serving instead \
                     of re-running it",
                );
            } else {
                match lamella_runner::load_deployed(artifact, resident_corlib()) {
                    Ok((module, entry)) => {
                        narrate("[lamella] running the deployed artifact");
                        let _ = run_deployed_with(&mut transport, &flash, &module, entry, &mut configure_vm);
                        crate::rp2350_pin_events::disarm_every_pin();
                        radio_at_program_end(&transport);
                    }
                    Err(reason) => report(&mut transport, &reason),
                }
            }
        }

        // SAFETY: the residence goes only to `serve_one_deploy_with_residence` below, beside `load`,
        // and is made first so that it would be dropped after it; the loop never ends, so neither is.
        let mut loaded = unsafe { crate::one_loaded_image::OneLoadedImage::new() };
        let mut load = lamella_runner::ArtifactLoad::new();
        loop {
            let served = serve_one_deploy_with_residence(
                &mut transport,
                &mut flash,
                &mut configure_vm,
                None,
                &mut loaded,
                &mut load,
            );
            if !matches!(served, Ok(Served::Nothing)) {
                crate::rp2350_pin_events::disarm_every_pin();
                radio_at_program_end(&transport);
            }
            match served {
                Ok(Served::RunRequested) => reset_to_run(), // EXEC(deployed): boot the deployed image
                Ok(Served::ResetRequested) => reset_to_serve(),
                Ok(Served::Handled | Served::Nothing) | Err(_) => {}
            }
        }
    }
}

#[cfg(not(target_os = "none"))]
fn main() {
    println!(
        "rp2350-csharp-interpreter for the {} is a bare-metal target; build for thumbv8m.main-none-eabi with serve,rp2350",
        lamella_wire::product_model::name(BOARD).unwrap_or("board")
    );
}
