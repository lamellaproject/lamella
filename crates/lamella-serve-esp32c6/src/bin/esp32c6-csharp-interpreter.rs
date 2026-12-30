//! The C# interpreter firmware for the ESP32-C6-DevKitC-1 (ESP32-C6, RISC-V RV32IMAC): the on-device
//! half of a Lamella Link deploy target, taking programs from the lamella CLI over the chip's
//! built-in USB Serial/JTAG controller, which the host sees as a serial port. A program a host
//! deploys is kept in the board's flash, in the deploy store's window (esp32c6_store.rs), and runs
//! at every boot. A program a host loads is held in RAM and runs until the next reset.
//!
//! Boot: the chip boots the image directly from flash, with no bootloader (memory-esp32c6.x,
//! esp32c6_boot.rs). On every boot -- a power cycle, a reset from the host, the reset button -- the
//! ROM maps the flash at 0x42000000 and jumps to `_start`, which stops the watchdogs, copies .data,
//! zeroes .bss and calls `rust_start`, so the firmware comes back by itself after any reset. It then
//! runs the stored program, if the window holds one, and serves the host. Code and constants
//! execute in place from flash, so the RAM holds the statics, the stack and, in all that they leave,
//! the programs' heap (esp32c6_memory.rs).
//!
//! Wire: the USB Serial/JTAG controller is a hardware CDC, so the firmware carries no USB device
//! stack: a byte FIFO at 0x6000F000 (EP1 data) and a configuration and status word at 0x6000F004
//! (bit 0 WR_DONE flushes the TX packet, bit 1 IN_EP_DATA_FREE says the TX FIFO has room, bit 2
//! OUT_EP_DATA_AVAIL says a received byte waits). ESP32-C6 Technical Reference Manual, the USB
//! Serial/JTAG Controller chapter.
//!
//! Build: cargo build -p lamella-serve-esp32c6 --bin esp32c6-csharp-interpreter --features serve,esp32c6
//!        --profile flash-speed --target riscv32imac-unknown-none-elf
//! Build: cargo build -p lamella-serve-esp32c6 --bin esp32c6-csharp-interpreter
//!        --features serve,esp32c6,resident-corlib
//!        --profile flash-speed --target riscv32imac-unknown-none-elf
//! Flash: copy `target/riscv32imac-unknown-none-elf/flash-speed/esp32c6-csharp-interpreter` to a name ending in `.elf` (the format is read from the extension, and
//!        cargo's riscv32imac output has none), then
//!        `lamella flash esp32c6-csharp-interpreter.elf --board espressif-esp32-c6-devkitc-1`, adding
//!        `--probe <the controller's MAC>` when several Espressif chips are attached. It lays the
//!        ELF out as the chip's direct-boot image -- the two words that select direct boot at flash
//!        offset 0, then each loadable byte at (its load address - 0x42000000): code, constants and
//!        .data's initial values (memory-esp32c6.x) -- and writes it over the chip's own USB
//!        Serial/JTAG controller, reading every byte back, then resets the chip to run it.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

/// The entry the ROM jumps to, the trap vector, the watchdogs and the RAM: everything this image
/// does before `rust_start`.
#[cfg(target_os = "none")]
#[path = "../esp32c6_boot.rs"]
mod esp32c6_boot;

/// The RAM: the stack with its guard, and the heap.
#[cfg(target_os = "none")]
#[path = "../esp32c6_memory.rs"]
mod esp32c6_memory;

/// The clock: the processor at 160 MHz.
#[cfg(target_os = "none")]
#[path = "../esp32c6_clock.rs"]
mod esp32c6_clock;

/// The monotonic millisecond clock this board gives the interpreter, read from the chip's SYSTIMER.
/// One module, included by `#[path]`, serves every firmware on this chip: what goes wrong in a clock
/// is subtle and worth having in one place. The core has no SysTick, so this is the SYSTIMER module
/// rather than the SysTick one the Cortex-M firmwares include.
#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/systimer_clock.rs"]
mod systimer_clock;

#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/one_loaded_image.rs"]
mod one_loaded_image;

/// The line this firmware writes over its wire when it panics.
#[cfg(target_os = "none")]
#[path = "../../../lamella-serve-core/src/panic_report.rs"]
mod panic_report;

/// The send through the USB Serial/JTAG controller's TX FIFO, which the wire and the fault reports
/// write through. Its byte-console functions are the Python firmware's, so this firmware leaves them
/// unused.
#[cfg(target_os = "none")]
#[allow(dead_code)]
#[path = "../esp32c6_usj.rs"]
mod esp32c6_usj;

/// The reset of the chip that starts the stored program.
#[cfg(target_os = "none")]
#[path = "../esp32c6_reset.rs"]
mod esp32c6_reset;

/// The deploy store: what to erase and program in the window, run through the store's block.
#[cfg(all(target_os = "none", not(feature = "baked-app")))]
#[path = "../esp32c6_store.rs"]
mod esp32c6_store;

#[cfg(target_os = "none")]
mod serve {
    extern crate alloc;
    use core::ptr::read_volatile;
    use lamella_runner::{FlashSink, Served, run_deployed_with, serve_one_deploy_with_residence};
    use lamella_wire::{Frame, FrameReader, Transport, TransportError, encode_frame};

    pub(crate) use crate::systimer_clock as clock;
    use crate::esp32c6_reset::{NOTHING, STOPPED, Stop, at_start, at_stop};

    /// The interpreter's working memory, a reclaiming heap (lamella-heap), so a program's dropped
    /// allocations return to it and a loop that allocates on every pass runs unbounded. It has all the
    /// RAM that the statics and the stack leave (esp32c6_memory.rs).
    #[global_allocator]
    static ALLOCATOR: lamella_heap::LockedHeap = lamella_heap::LockedHeap::empty();

    /// A panic tells the host why the firmware stopped, how much of the heap was in use, and then starts
    /// the firmware again ([`stop`]).
    #[panic_handler]
    fn panic(info: &core::panic::PanicInfo) -> ! {
        let location = info.location().map(|at| (at.file(), at.line(), at.column()));
        let heap = crate::panic_report::HeapUse {
            live: ALLOCATOR.live_lockfree(),
            carved: ALLOCATOR.carved_lockfree(),
            arena: crate::esp32c6_memory::len(),
        };
        let mut why = crate::esp32c6_memory::Text::new();
        let _ = crate::panic_report::write_panic_line(&mut why, location, &info.message(), Some(heap));
        stop(why.as_str(), lamella_cil_runtime::exit_code::FATAL_STOP)
    }

    /// Ends the firmware after a panic or a fault: the host reads `why` on the program's error stream and the
    /// end of the program with the code `exit`, and the chip starts again, unless it has just done so
    /// ([`at_stop`]).
    ///
    /// Nothing here uses the heap, whose lack of room is the likeliest reason to be here, or a static that
    /// `_start` has to set up first. The console is one of its own: [`WIRE`] may have given up on a host that
    /// reads again by now, and would drop the report.
    fn stop(why: &str, exit: i32) -> ! {
        use crate::esp32c6_usj::{Console, Controller, PACKET, Usj};
        let then = at_stop(boot_word());
        keep_boot_word(STOPPED);
        if then != Stop::Stay {
            let console = Console::new(WIRE_BOUND);
            let mut in_packet = 0;
            lamella_runner::report_abort(why, exit, &mut |byte| {
                console.byte(&mut Usj, byte);
                in_packet += 1;
                if in_packet == PACKET {
                    Usj.flush();
                    in_packet = 0;
                }
            });
            Usj.flush();
            if then == Stop::ReportAndReset {
                reset(&console);
            }
        }
        loop {
            core::hint::spin_loop();
        }
    }

    fn rd(address: usize) -> u32 {
        unsafe { read_volatile(address as *const u32) }
    }

    // The USB Serial/JTAG controller's hardware CDC (ESP32-C6 Technical Reference Manual): what the
    // wire reads. What it sends goes through `esp32c6_usj`.
    const USJ_EP1: usize = 0x6000_F000; // data FIFO (byte in bits [7:0])
    const USJ_EP1_CONF: usize = 0x6000_F004;
    const OUT_EP_DATA_AVAIL: u32 = 1 << 2; // 1 = an RX byte is waiting

    /// The wire's send. The wait for room is bounded, so a host that has closed its port cannot hold
    /// the firmware forever; a send follows a request, so a host is normally there to drain the FIFO,
    /// and a byte waits for room for up to three seconds. Once a byte has waited that long, the send
    /// stops waiting until the FIFO takes a byte again, so a stored program that prints with no host
    /// reading runs at its own pace.
    static WIRE: crate::esp32c6_usj::Console = crate::esp32c6_usj::Console::new(WIRE_BOUND);
    /// How many reads of the controller's status word a byte waits for room.
    const WIRE_BOUND: u32 = 3_000 * crate::esp32c6_usj::READS_IN_A_MILLISECOND;

    /// Send a byte stream, flushing each <=64-byte FIFO-load (a frame longer than the FIFO must be
    /// flushed in pieces or IN_EP_DATA_FREE never clears).
    fn usj_send(bytes: &[u8]) {
        WIRE.send(&mut crate::esp32c6_usj::Usj, bytes);
    }

    /// Print a u32 as 8 hex digits over the wire, for the clock's self-check below.
    #[cfg(feature = "clock-selfcheck")]
    fn usj_hex(mut value: u32) {
        let mut out = [0u8; 8];
        let mut i = 8;
        while i > 0 {
            i -= 1;
            out[i] = b"0123456789abcdef"[(value & 0xf) as usize];
            value >>= 4;
        }
        usj_send(&out);
    }

    /// Where every entry of the trap vector lands (esp32c6_boot.rs): a processor fault, such as a stack that
    /// has no room left, tells the host what it was and starts the firmware again ([`stop`]). No interrupt
    /// arrives here, because this image enables none.
    #[unsafe(no_mangle)]
    extern "C" fn trap_handler() -> ! {
        let mut why = crate::esp32c6_memory::Text::new();
        let _ = crate::esp32c6_memory::describe_fault(&mut why, &crate::esp32c6_boot::fault());
        stop(why.as_str(), lamella_cil_runtime::exit_code::PROCESSOR_FAULT)
    }

    #[cfg(feature = "resident-corlib")]
    static CORLIB: &[u8] = include_bytes!(env!("LAMELLA_CORLIB_IMAGE"));

    /// The corlib a deployed bare PE resolves against, on the store's seam rather than in each
    /// caller's arguments, so that booting a deployed program and debugging it cannot disagree about
    /// what this firmware holds.
    fn resident_corlib() -> Option<&'static [u8]> {
        #[cfg(feature = "resident-corlib")]
        {
            Some(CORLIB)
        }
        #[cfg(not(feature = "resident-corlib"))]
        {
            None
        }
    }

    /// The store's block, which `build.rs` encodes from `store/routines.rs`: the words, where the
    /// page program routine starts in them and where the entry starts.
    #[cfg(not(feature = "baked-app"))]
    #[allow(dead_code)]
    mod store_block {
        include!(concat!(env!("OUT_DIR"), "/store_block.rs"));
    }

    /// The store's block in RAM, where it must run: while it erases or programs, the flash pins
    /// belong to the GPIO matrix and nothing can be fetched from the flash. `_start` copies it here
    /// with the rest of `.data` at every boot. Named, so that a debugger finds it.
    #[cfg(not(feature = "baked-app"))]
    #[unsafe(link_section = ".data.lamella_esp32c6_store_block")]
    #[unsafe(no_mangle)]
    #[used]
    static LAMELLA_ESP32C6_STORE_BLOCK: [u32; store_block::STORE_BLOCK.len()] = store_block::STORE_BLOCK;

    /// The RAM the block keeps the flash pins' registers in while it runs. The block also leaves here
    /// how many reads of the cache controller's control register each of its invalidates took. Named,
    /// so that a debugger finds those counts.
    #[cfg(not(feature = "baked-app"))]
    #[unsafe(no_mangle)]
    static mut LAMELLA_ESP32C6_STORE_SCRATCH: [u32; crate::esp32c6_store::SCRATCH_WORDS] =
        [0; crate::esp32c6_store::SCRATCH_WORDS];

    /// How many status reads the block makes after each erase or page program before it gives up on
    /// the flash: enough to outlast the flash's slowest sector erase, 400 ms, while one status read
    /// takes at least 0.2 microseconds.
    #[cfg(not(feature = "baked-app"))]
    const STORE_POLLS: u32 = 1 << 21;

    #[cfg(not(feature = "baked-app"))]
    unsafe extern "C" {
        /// The first byte of the deploy store's window, as the memory map names it
        /// (memory-esp32c6.x).
        static _store_window_start: u8;
        /// The byte after the window's last.
        static _store_window_end: u8;
    }

    /// Where the ROM maps the flash for an image it boots directly: flash offset `k` reads at
    /// `FLASH_MAP + k`.
    #[cfg(not(feature = "baked-app"))]
    const FLASH_MAP: usize = 0x4200_0000;

    /// The deploy store's window as it reads now, through the cache.
    #[cfg(not(feature = "baked-app"))]
    fn store_window() -> &'static [u8] {
        let start = &raw const _store_window_start as usize;
        let end = &raw const _store_window_end as usize;
        // SAFETY: the memory map names this span for the store, and the ROM maps it for an image it
        // boots directly. Only the store's block writes it, and the block ends each write by
        // invalidating the cache over the whole flash window, so a slice taken after a write reads
        // the bytes the write left.
        unsafe { core::slice::from_raw_parts(start as *const u8, end - start) }
    }

    /// The chip this firmware runs on, as its store needs it: the block run from RAM, and the
    /// window read through the cache.
    #[cfg(not(feature = "baked-app"))]
    struct FlashChip;

    #[cfg(not(feature = "baked-app"))]
    impl crate::esp32c6_store::Chip for FlashChip {
        fn run(&mut self, operation: u32, offset: u32, len: u32, records: &[u32]) -> u32 {
            let entry = &raw const LAMELLA_ESP32C6_STORE_BLOCK as usize + store_block::STORE_ENTRY as usize;
            // SAFETY: `entry` is the block's entry, in RAM. It takes six word arguments, returns a
            // word and uses 64 bytes of this stack. It reads `records` and writes the scratch area,
            // both in RAM, and touches only the flash pins, which it puts back as it found them, the
            // flash and the cache's sync registers. Interrupts are off: this firmware never turns
            // them on, so nothing fetches from the flash while its pins belong to the GPIO matrix.
            let entry: extern "C" fn(u32, u32, u32, u32, u32, u32) -> u32 = unsafe { core::mem::transmute(entry) };
            // SAFETY: an instruction-fetch fence has no operands and changes no register or memory.
            unsafe { core::arch::asm!("fence.i", options(nostack, preserves_flags)) };
            entry(
                operation,
                offset,
                len,
                records.as_ptr() as usize as u32,
                &raw mut LAMELLA_ESP32C6_STORE_SCRATCH as usize as u32,
                STORE_POLLS,
            )
        }

        fn window(&self) -> &[u8] {
            store_window()
        }
    }

    /// The deploy store: the flash window the memory map names, written by the store's block from
    /// this firmware's RAM. A deployed program lands there and runs at every boot.
    #[cfg(not(feature = "baked-app"))]
    struct C6Store(crate::esp32c6_store::Store<FlashChip>);

    #[cfg(not(feature = "baked-app"))]
    impl C6Store {
        fn new() -> Self {
            let base = (&raw const _store_window_start as usize - FLASH_MAP) as u32;
            Self(crate::esp32c6_store::Store::new(FlashChip, base))
        }
    }

    #[cfg(not(feature = "baked-app"))]
    impl FlashSink for C6Store {
        /// The window, through the cache: where a deploy writes, and where a boot looks for a program.
        fn image_slice(&self) -> &'static [u8] {
            store_window()
        }

        fn erase(&mut self) {
            self.0.erase();
        }

        fn erase_unit(&self) -> Option<usize> {
            Some(crate::esp32c6_store::SECTOR)
        }

        fn erase_range(&mut self, offset: usize, len: usize) -> bool {
            self.0.erase_range(offset, len)
        }

        fn program(&mut self, image: &[u8]) -> bool {
            self.0.program(image)
        }

        fn program_chunk(&mut self, offset: usize, chunk: &[u8], total: usize) -> bool {
            self.0.program_chunk(offset, chunk, total)
        }

        fn resident_corlib(&self) -> Option<&'static [u8]> {
            resident_corlib()
        }
    }

    #[cfg(feature = "baked-app")]
    static APP: &[u8] = include_bytes!(env!("LAMELLA_APP_IMAGE"));

    /// The deploy seam of a `baked-app` build, which carries its program in its own image and keeps
    /// no deployed program, so the runner refuses every deploy request before reaching any of these.
    #[cfg(feature = "baked-app")]
    struct NoDeployStore;

    #[cfg(feature = "baked-app")]
    impl FlashSink for NoDeployStore {
        /// The program a boot finds: the one the build embedded.
        fn image_slice(&self) -> &'static [u8] {
            APP
        }

        /// Nothing a deploy can write.
        fn window_len(&self) -> usize {
            0
        }

        fn erase(&mut self) {}

        fn program(&mut self, _image: &[u8]) -> bool {
            false
        }

        fn keeps_deploys(&self) -> bool {
            false
        }

        fn resident_corlib(&self) -> Option<&'static [u8]> {
            resident_corlib()
        }
    }

    /// The store this build keeps: the deploy store, or, in a `baked-app` build, the program the
    /// build embedded.
    #[cfg(not(feature = "baked-app"))]
    fn store() -> C6Store {
        C6Store::new()
    }

    #[cfg(feature = "baked-app")]
    fn store() -> NoDeployStore {
        NoDeployStore
    }

    /// Kept across a reset that keeps the chip's RAM -- one over the USB serial lines, or this
    /// firmware's own -- because `_start` neither copies nor zeroes `.noinit`. A panic or a fault leaves a word
    /// here for the boots that follow, by the rules of esp32c6_reset.rs.
    #[unsafe(link_section = ".noinit")]
    static mut BOOT_WORD: u32 = 0;

    /// The word that is kept.
    fn boot_word() -> u32 {
        // SAFETY: a word of `.noinit`, which only this function and `keep_boot_word` name, and nothing runs
        // beside them.
        unsafe { core::ptr::read_volatile(&raw const BOOT_WORD) }
    }

    /// Keeps `word`.
    fn keep_boot_word(word: u32) {
        // SAFETY: as for `boot_word`.
        unsafe { core::ptr::write_volatile(&raw mut BOOT_WORD, word) };
    }

    /// Runs the program stored on this board, if the store holds one, as every boot does: under the
    /// scheduler, polling the wire between bursts of the program, so that a host's HELLO takes the
    /// board back. A stored program that does not load is reported to the host instead.
    fn run_stored(transport: &mut UsjTransport, flash: &impl FlashSink) {
        let stored = flash.image_slice();
        if !matches!(stored.get(..2), Some(b"LM" | b"MZ")) {
            return;
        }
        match lamella_runner::load_deployed(stored, flash.resident_corlib()) {
            Ok((module, entry)) => {
                let _ = run_deployed_with(transport, flash, &module, entry, &mut configure_vm);
            }
            Err(reason) => report(transport, &reason),
        }
    }

    /// Tells a host why this boot did not run the stored program: the reason on the standard error
    /// stream, then the end of a run stopped by a fatal error, both unasked (sequence 0), as a boot's
    /// run sends its output.
    fn report(transport: &mut UsjTransport, reason: &str) {
        use lamella_runner::debug;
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

    /// Resets the chip (esp32c6_reset.rs), once the host has read what was sent last through `console`, unless
    /// it has stopped reading. The boot that follows runs the stored program, or serves the host after a stop.
    fn reset(console: &crate::esp32c6_usj::Console) -> ! {
        crate::esp32c6_reset::reset_to_run(
            console,
            &mut crate::esp32c6_usj::Usj,
            &mut crate::esp32c6_reset::LpAon,
        );
        loop {
            core::hint::spin_loop();
        }
    }

    /// The lamella-wire carrier over the USB-Serial-JTAG: `send` writes an encoded frame (flushed
    /// per FIFO-load); `poll` drains the RX FIFO into the frame reader.
    struct UsjTransport {
        reader: FrameReader,
    }

    impl UsjTransport {
        fn new() -> Self {
            Self { reader: FrameReader::new() }
        }
    }

    impl Transport for UsjTransport {
        /// The largest payload the protocol carries. The USB Serial/JTAG controller takes an OUT
        /// packet only when its FIFO has room, so a frame of any length arrives whole however long
        /// the firmware is busy, and the reader assembles any length a header can state.
        fn max_inbound_payload(&self) -> Option<usize> {
            Some(lamella_wire::MAX_PAYLOAD)
        }

        fn send(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), TransportError> {
            usj_send(&encode_frame(msg_type, seq, payload).ok_or(TransportError::PayloadTooLarge)?);
            Ok(())
        }

        fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
            while rd(USJ_EP1_CONF) & OUT_EP_DATA_AVAIL != 0 {
                let byte = rd(USJ_EP1) as u8;
                self.reader.push(&[byte]);
            }
            Ok(self.reader.next_frame())
        }
    }

    /// Install the board seams on a fresh evaluation `Vm` (the runner's `_with` hook), under the name
    /// every firmware in this tree gives that hook.
    ///
    /// The clock goes in on EVERY path and behind no feature. All three ways a program reaches this
    /// board -- deployed, debug-attached, and sent over the wire -- come through here, and a clock
    /// installed on only some of them would make a program's timing depend on how it was started.
    fn configure_vm(vm: &mut lamella_cil_runtime::Vm) {
        vm.set_clock(clock::now_ms, clock::sleep_ms);
    }

    /// Report this board's own clock over the wire and halt, so a HOST can time the board's
    /// milliseconds against an independent oracle -- its own wall clock. A diagnostic build
    /// (`clock-selfcheck`), never a serving one.
    ///
    /// WHY IT IS A SEPARATE MODE. A program's `Thread.Sleep(3000)` taking about three seconds also
    /// tests the clock, but its timing includes the deploy, the class library and the interpreter,
    /// so a wrong answer would not say which was wrong. This mode measures the clock alone.
    ///
    /// WHAT MAKES IT A MEASUREMENT RATHER THAN A SELF-REPORT. A clock cannot check its own rate --
    /// asking it how long it waited returns the number it was told to wait for, whatever the
    /// hardware did. So this prints a marker, waits a fixed interval BY THE BOARD'S OWN CLOCK, and
    /// prints another; the host times the gap between the two lines arriving. A clock running at
    /// half rate takes twice as long to arrive, and no amount of internal consistency hides that.
    ///
    /// The SHORT wait comes first as a negative control: it proves the channel can deliver two
    /// markers close together, so a long gap afterwards is the clock and not the transport.
    #[cfg(feature = "clock-selfcheck")]
    fn clock_selfcheck() -> ! {
        usj_send(b"\r\nCLOCK-SELFCHECK esp32c6 systimer\r\n");

        let report = |label: &[u8], wait_ms: u64| {
            let start = clock::now_ms();
            usj_send(label);
            usj_send(b" start=");
            usj_hex(start as u32);
            usj_send(b"\r\n");
            let deadline = start.saturating_add(wait_ms);
            while clock::now_ms() < deadline {
                clock::sleep_ms(wait_ms);
            }
            let end = clock::now_ms();
            usj_send(label);
            usj_send(b" end=");
            usj_hex(end as u32);
            usj_send(b" elapsed=");
            usj_hex((end - start) as u32);
            usj_send(b"\r\n");
        };

        report(b"CTRL0ms", 0);
        report(b"WAIT1000ms", 1_000);
        report(b"WAIT3000ms", 3_000);
        usj_send(b"CLOCK-SELFCHECK done\r\n");
        loop {
            core::hint::spin_loop();
        }
    }

    /// The image entry: `_start` has stopped the watchdogs, copied .data and zeroed .bss, so every
    /// static is valid here. Give the heap its RAM, install the clock, then serve.
    #[cfg_attr(feature = "clock-selfcheck", allow(unreachable_code))]
    #[unsafe(no_mangle)]
    extern "C" fn rust_start() -> ! {
        // SAFETY: nothing before this line allocates, and it runs once.
        unsafe { crate::esp32c6_memory::give_to(&ALLOCATOR) };

        lamella_runner::note_monotonic_clock(clock::install());

        #[cfg(feature = "clock-selfcheck")]
        clock_selfcheck();

        lamella_runner::set_board_identity(lamella_wire::product_model::ESP32_C6, 0, 0);

        let mut flash = store();
        let mut transport = UsjTransport::new();
        let (serve, word) = at_start(boot_word());
        keep_boot_word(word);
        if serve {
            report(
                &mut transport,
                "The firmware stopped the last time it ran, so this boot serves the host instead of \
                 running the program stored on this board.",
            );
        } else {
            run_stored(&mut transport, &flash);
        }
        // SAFETY: the residence goes only to `serve_one_deploy_with_residence` below, beside `load`,
        // and is made first so that it would be dropped after it; the loop never ends, so neither is.
        let mut loaded = unsafe { crate::one_loaded_image::OneLoadedImage::new() };
        let mut load = lamella_runner::ArtifactLoad::new();
        loop {
            match serve_one_deploy_with_residence(
                &mut transport,
                &mut flash,
                &mut configure_vm,
                None,
                &mut loaded,
                &mut load,
            ) {
                Ok(Served::RunRequested) => reset(&WIRE),
                Ok(Served::ResetRequested) => {}
                Ok(Served::Handled) => keep_boot_word(NOTHING),
                Ok(Served::Nothing) | Err(_) => {}
            }
        }
    }
}

#[cfg(not(target_os = "none"))]
fn main() {
    println!(
        "esp32c6-csharp-interpreter is a bare-metal target; build it for riscv32imac-unknown-none-elf with --features serve,esp32c6"
    );
}
