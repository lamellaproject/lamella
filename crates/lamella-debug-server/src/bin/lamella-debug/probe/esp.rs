//! An Espressif chip debugged through its own USB-Serial-JTAG controller: the board's USB port is the
//! probe, and it reaches that chip alone. The chip behind the controller is named from the probe
//! alone, its MAC address checked against the controller's serial number, and its RISC-V hart is
//! debugged by a [`RiscvBackend`], with the chip's watchdogs held stopped while the hart is halted.
//!
//! A launch writes the program to the chip's flash, laid out to run in place from the named board's
//! flash ([`lamella_esp_image`]), with every byte read back, and starts it from a reset, held at its
//! first instruction before any of it runs. An attach takes the program already on the chip where it
//! runs, and writes nothing. Either way, what a program that keeps a console ring prints is followed while
//! it runs.
//!
//! The chip is the one the named board carries, as its row in the chip table describes it, and a
//! probe that reaches another chip is refused before anything is written. A listing of the program's
//! code reads the instruction set extensions that the chip's row gives.

use super::{Part, ProbePlan};
use lamella_dap::DebugBackend;
use lamella_debug_device::program::DebugProgram;
use lamella_debug_riscv::{Extensions, HaltHook, RiscvBackend};
use lamella_esp_image::{BootImage, FlashSettings, Form};
use lamella_esp_usb_jtag::chip::{ESP32_C6, ESP32_S31, EspChip};
use lamella_esp_usb_jtag::flash::SpiFlash;
use lamella_esp_usb_jtag::usb::{UsbTarget, open_chip};
use lamella_esp_usb_jtag::watchdog::Held;

/// `e_machine` of an ELF for RISC-V, as `lamella-elf` writes one.
const EM_RISCV: u16 = 243;

/// The chip an Espressif part is, as its row in the chip table describes it, or `None` for a part
/// that is not an Espressif chip.
fn chip_of(part: Part) -> Option<&'static EspChip> {
    match part {
        Part::Esp32C6 => Some(&ESP32_C6),
        Part::Esp32S31 => Some(&ESP32_S31),
        _ => None,
    }
}

/// The chip of the board `plan` names: `None` where it names no board, or a board with no Espressif
/// chip this debugger reaches.
fn named_chip(plan: &ProbePlan) -> Option<&'static EspChip> {
    plan.board.as_ref().and_then(|board| board.part).and_then(chip_of)
}

/// Where `part`'s chip maps its flash for execution: the base of the window its cache maps the flash
/// into, as the chip's row gives it, or 0 for a part whose row does not say how its ROM boots.
pub(super) fn flash_window(part: Part) -> u32 {
    chip_of(part).and_then(|chip| chip.boot).map_or(0, |boot| boot.flash_window.base)
}

/// Refuses a pairing of probe and board that cannot be right, before anything is opened or written:
/// an Espressif chip's own controller, `controller`, with a board that has no Espressif chip this
/// debugger reaches through one, and a board that has one with any other probe, since this debugger
/// reaches that chip through its own controller alone. A launch that names no board is not refused
/// here.
///
/// # Errors
/// The pairing, in words for the user.
pub(super) fn check_the_pairing(plan: &ProbePlan, controller: bool) -> Result<(), String> {
    let Some(board) = plan.board.as_ref() else {
        return Ok(());
    };
    match named_chip(plan) {
        None if controller => Err(format!(
            "the board on this probe is not {id}: the probe is an Espressif chip's own USB-Serial-JTAG, \
             which reaches that chip alone, and {id} has no chip this debugger reaches through one. \
             Nothing was written. Check which board this probe is on, or name the board it is.",
            id = board.id
        )),
        Some(chip) if !controller => Err(format!(
            "{id} carries an {chip}, which this debugger reaches only through the chip's own \
             USB-Serial-JTAG, and the device {serial} is another kind of probe. Nothing was written. Name \
             the board's own USB-Serial-JTAG as the device: \"probe:\" and the chip's MAC address.",
            id = board.id,
            chip = chip.name,
            serial = plan.serial
        )),
        _ => Ok(()),
    }
}

/// The backend for `plan` through an Espressif chip's own controller: the chip reached and named; for
/// a launch, the program written and started from a reset, held at its entry, or, with
/// `stopAtEntry`, at the first line of its `Main`; for an attach, the program on the chip taken where
/// it runs. Its hart is debugged with `debug`'s source map, and its console ring followed.
///
/// # Errors
/// Why the session cannot start, in words for the user: a program that is not one for the chip, a
/// write that names no board, and a program that cannot run in place from the board's flash, each
/// refused before anything is opened; a chip that cannot be reached, is not the named board's, or
/// could not be written.
pub(super) fn backend(plan: &ProbePlan, debug: DebugProgram) -> Result<Box<dyn DebugBackend>, String> {
    check_program(plan)?;
    let image = image_for(plan)?;
    let (mut target, identity) = open_chip(Some(&plan.serial))
        .map_err(|error| format!("could not reach the chip behind {}: {error}", plan.serial))?;
    let chip = the_chip(plan, identity.chip)?;
    eprintln!(
        "probe: the {}'s own USB-Serial-JTAG, serial {}, chip revision v{}.{}",
        chip.name, plan.serial, identity.revision.0, identity.revision.1
    );
    if let Some(image) = &image {
        write(&mut target, &chip, image)?;
        eprintln!(
            "deploy: {}, {} bytes from flash offset {:#x}, every byte read back",
            plan.program,
            image.bytes.len(),
            image.flash_offset
        );
    }
    let main = if image.is_some() && plan.stop_at_entry { stop_at_entry(&debug) } else { None };
    let ring = debug.console;
    let hook = Watchdogs(Held::new(chip.watchdogs));
    let mut backend = RiscvBackend::new(target, hook, debug).with_extensions(extensions(&chip));
    if let Some(image) = image {
        backend = backend.starting_from_reset(image.entry, main);
    }
    if let Some(ring) = ring {
        backend = backend.with_console(ring);
    }
    Ok(Box::new(backend))
}

/// The chip a session debugs: `found`, the chip the probe reaches, which must be the chip of the
/// board `plan` names, where it names one.
///
/// # Errors
/// A probe that reaches another chip than the named board's, in words for the user.
fn the_chip(plan: &ProbePlan, found: EspChip) -> Result<EspChip, String> {
    let (Some(board), Some(chip)) = (plan.board.as_ref(), named_chip(plan)) else {
        return Ok(found);
    };
    if found == *chip {
        return Ok(found);
    }
    Err(format!(
        "the chip behind {serial} is an {found}, and {board} carries an {chip}. Nothing was written. Check \
         which board this probe is on, or name the board it is.",
        serial = plan.serial,
        found = found.name,
        board = board.id,
        chip = chip.name
    ))
}

/// The extensions beyond RV32IMAC that `chip`'s harts implement, as its row gives them: the
/// instructions a listing of the program's code reads.
fn extensions(chip: &EspChip) -> Extensions {
    let row = chip.extensions;
    Extensions {
        f: row.f,
        zcb: row.zcb,
        zcmp: row.zcmp,
        zcmt: row.zcmt,
        zba: row.zba,
        zbb: row.zbb,
        zbc: row.zbc,
        zbs: row.zbs,
    }
}

/// Where a launch that stops at its entry stops: the first line of the program's `Main`, past its
/// prologue, as on every other part ([`super::program_main`]). `None` where the program's debug
/// information names no single `Main`, and the session then stops at the program's entry and says
/// so.
fn stop_at_entry(debug: &DebugProgram) -> Option<u32> {
    let main = super::program_main(&debug.names, &debug.entry, debug.image_base).map(|main| {
        lamella_debug_device::program::past_the_prologue(&debug.locals, &debug.lines, debug.image_base, main)
    });
    if main.is_none() {
        crate::launch::say(String::from(
            "stopAtEntry: the program's debug information names no single Main, so the session stops at the \
             program's entry",
        ));
    }
    main
}

/// What `plan` writes: for a write, its program laid out to run in place from the flash of the board
/// it names, for the chip that board carries, as `lamella flash` lays it out for that board; for an
/// attach, nothing, whatever the program on the chip was written for.
///
/// # Errors
/// A write that names no board, why the program cannot run in place from the board's flash, in the
/// image builder's words, and a file that cannot be read.
fn image_for(plan: &ProbePlan) -> Result<Option<BootImage>, String> {
    if plan.attach {
        return Ok(None);
    }
    let (board, chip, flash) = board_flash(plan)?;
    let program = &plan.program;
    let bytes = std::fs::read(program).map_err(|error| format!("could not read {program}: {error}"))?;
    lamella_esp_image::build(chip, &bytes, Form::InPlace(flash)).map(Some).map_err(|why| {
        format!("{program} cannot run in place from the flash of {board}: {why}. Nothing was written.")
    })
}

/// The board `plan` names, with the chip and the flash its row in `lamella flash`'s table gives: the
/// chip, whose ROM boots the image, and the flash's size, which bounds the image, with the mode and
/// clock the header of an image the chip's ROM loads asks for.
///
/// # Errors
/// A launch that names no board, and a board `lamella flash` does not write through an Espressif
/// route, each in words for the user.
fn board_flash(plan: &ProbePlan) -> Result<(&str, &'static EspChip, FlashSettings), String> {
    let Some(board) = plan.board.as_ref() else {
        return Err(format!(
            "{} is laid out for the flash of the board it runs on, and this launch names no board. Nothing \
             was written. Name the board, so that its flash's size, mode and clock come from its row.",
            plan.program
        ));
    };
    let row = lamella_flash_routes::programmer_for(&board.id)?;
    let (Some(chip), Some(flash)) = (row.programmer.esp_chip(), row.programmer.esp_flash()) else {
        return Err(format!(
            "lamella flash does not write {} through an Espressif chip's own controller, so its flash is not \
             known here. Nothing was written.",
            board.id
        ));
    };
    Ok((&board.id, chip, flash))
}

/// Writes `image` to `chip`'s flash, every byte read back, and leaves the hart halted with the flash
/// pins and the watchdogs as the write found them. The routines and their buffers use the RAM the
/// chip's row names: the hart runs nothing else while the chip is written, and the program written
/// sets its own memory up as it starts.
///
/// # Errors
/// A chip whose row gives no flash pins or routine RAM, and why the program is not on the chip, for
/// the user.
fn write(target: &mut UsbTarget, chip: &EspChip, image: &BootImage) -> Result<(), String> {
    let Some(reach) = chip.flash else {
        return Err(format!(
            "the chip table gives the {} no flash pins or routine RAM, so this debugger cannot write it. Nothing was written.",
            chip.name
        ));
    };
    let mut flash = SpiFlash::attach(target, chip, &reach)
        .map_err(|error| format!("could not reach the chip's flash: {error}. Nothing was written."))?;
    let written = flash.write(image.flash_offset, &image.bytes);
    let finished = flash.finish();
    written.map_err(|error| format!("could not write the program to the chip's flash: {error}"))?;
    finished.map_err(|error| {
        format!("the program was written, but the chip could not be put back as the write found it: {error}")
    })
}

/// Refuses a program that is not a 32-bit RISC-V ELF: an assembly, which this debugger builds for a
/// micro:bit v1 alone, or an ELF for another machine, whose addresses mean nothing on the chip. The
/// refusal names the chip of the board `plan` names, or an Espressif chip where it names none.
///
/// # Errors
/// The program, in words for the user.
fn check_program(plan: &ProbePlan) -> Result<(), String> {
    let program = &plan.program;
    let chip = named_chip(plan).map_or_else(|| String::from("an Espressif chip"), |chip| format!("an {}", chip.name));
    let mut header = [0u8; 20];
    std::fs::File::open(program)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut header))
        .map_err(|error| format!("could not read {program}: {error}"))?;
    if !header.starts_with(b"\x7fELF") {
        return Err(format!(
            "{program} is an assembly, and an assembly is debugged directly only on a micro:bit v1. A program \
             for {chip} is debugged from its ELF."
        ));
    }
    let machine = u16::from_le_bytes([header[18], header[19]]);
    if header[4] != 1 || header[5] != 1 || machine != EM_RISCV {
        return Err(format!(
            "{program} is not a program for a 32-bit RISC-V chip, so it cannot be debugged on {chip}"
        ));
    }
    Ok(())
}

/// The chip's watchdogs, held stopped while its hart is halted: the session's halt hook. They keep
/// counting through a halt, and would reset the chip under it.
struct Watchdogs(Held);

impl HaltHook<UsbTarget> for Watchdogs {
    fn halted(&mut self, target: &mut UsbTarget) -> Result<(), String> {
        self.0.hold(target).map_err(|error| format!("could not stop the chip's watchdogs: {error}"))
    }

    fn resuming(&mut self, target: &mut UsbTarget) -> Result<(), String> {
        match self.0.let_go(target) {
            Ok(None) => Ok(()),
            Ok(Some((address, saved, read))) => Err(format!(
                "the watchdog register at {address:#010x} reads {read:#010x}, not {saved:#010x} as it was"
            )),
            Err(error) => Err(format!("could not start the chip's watchdogs again: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ProbeKind, USB_SERIAL_JTAG, probe_named, probes_among};
    use super::*;

    /// A controller's USB serial number, a MAC address in the form a controller gives one. It is one
    /// set aside for documentation (RFC 7042), so no attached controller has it.
    const C6: &str = "00:00:5E:00:53:C6";
    /// The catalog's ESP32-C6-DevKitC-1.
    const C6_BOARD: &str = "espressif-esp32-c6-devkitc-1";
    /// Another controller's USB serial number, from the same range set aside for documentation.
    const S31: &str = "00:00:5E:00:53:31";
    /// The catalog's ESP32-S31-Function-CoreBoard-1.
    const S31_BOARD: &str = "espressif-esp32-s31-function-coreboard-1";

    fn plan(serial: &str, board: Option<&str>, program: &str, attach: bool) -> ProbePlan {
        ProbePlan::new(serial, board, program, attach)
            .unwrap_or_else(|reason| panic!("{serial} {board:?} attach={attach}: {reason}"))
    }

    /// An empty scratch folder of `test`'s own.
    fn scratch(test: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lamella-debug-esp-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        dir
    }

    /// `bytes` written to `name` in `dir`, as the path a plan names.
    fn file(dir: &std::path::Path, name: &str, bytes: &[u8]) -> String {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write the file");
        path.to_string_lossy().into_owned()
    }

    /// A program with no source map: a session by address.
    fn by_address() -> DebugProgram {
        DebugProgram {
            image: Vec::new(),
            image_base: 0,
            lines: Vec::new(),
            names: Vec::new(),
            files: Vec::new(),
            entry: String::new(),
            frames: Vec::new(),
            locals: lamella_debug_device::program::LocalSections::default(),
            unwind: lamella_debug_device::program::UnwindTables::default(),
            console: None,
        }
    }

    /// An ELF header for `machine`: 32-bit and little-endian, as far as the checks read.
    fn elf_header(machine: u16) -> Vec<u8> {
        let mut header = b"\x7fELF\x01\x01\x01".to_vec();
        header.resize(18, 0);
        header.extend(machine.to_le_bytes());
        header.resize(52, 0);
        header
    }

    /// The ids this build lists a controller by are the ones its crate opens it by.
    #[test]
    fn the_controllers_ids_are_the_ones_its_crate_opens_it_by() {
        assert_eq!(
            USB_SERIAL_JTAG,
            (lamella_esp_usb_jtag::ESPRESSIF_VID, lamella_esp_usb_jtag::USB_SERIAL_JTAG_PID)
        );
    }

    /// **AN ESP32-C6 AND AN ESP32-S31 ARE WRITTEN AS WELL AS ATTACHED TO.** Each one's board chooses its
    /// part, for a launch that writes as for an attach, with the part named, and the part is that chip's
    /// row of the chip table.
    #[test]
    fn an_espressif_board_chooses_its_part_for_a_write_and_for_an_attach() {
        for (board, part, chip) in [(C6_BOARD, Part::Esp32C6, ESP32_C6), (S31_BOARD, Part::Esp32S31, ESP32_S31)] {
            for attach in [false, true] {
                let planned = plan(C6, Some(board), "program.elf", attach);
                assert!(planned.part == part && planned.part_named, "{board} attach={attach}");
            }
            assert_eq!(chip_of(part), Some(&chip), "{board}");
        }
        assert_eq!(chip_of(Part::Nrf51), None);
    }

    /// **AN ESPRESSIF PART's FLASH IS WHERE ITS CHIP's CACHE MAPS IT**, as each chip's row gives it: the
    /// ESP32-C6's window at `0x4200_0000`, the ESP32-S31's at `0x4000_0000`.
    #[test]
    fn an_espressif_parts_flash_is_where_its_chips_cache_maps_it() {
        assert_eq!(Part::Esp32C6.flash_base(), 0x4200_0000);
        assert_eq!(Part::Esp32S31.flash_base(), 0x4000_0000);
    }

    /// **WHERE AN ESPRESSIF CHIP's PROGRAM LOADS IS THE IMAGE BUILDER's TO JUDGE.** A program that runs in
    /// place from the flash starts past two words, not at the flash's base: on an ESP32-C6, the words
    /// that select direct boot, and on an ESP32-S31, the words its first stage checks. The write is not
    /// refused here for that.
    #[test]
    fn a_program_loading_past_the_flash_s_base_is_not_refused_for_it_before_the_image_builder() {
        for (serial, board, image_base) in [(C6, C6_BOARD, 0x4200_0008), (S31, S31_BOARD, 0x4000_3008)] {
            let write = plan(serial, Some(board), "boot.elf", false);
            let elf = super::super::Producer::Elf { image_base };
            assert_eq!(super::super::refuse_the_write(&write, "boot.elf", elf), Ok(()), "{board}");
        }
    }

    /// **A CONTROLLER IS OPENED AS ONE.** One the enumeration passed over is listed, and a launch naming
    /// its serial number, the chip's MAC address, in either case, takes the controller's arm.
    #[test]
    fn an_attached_controller_is_opened_as_one() {
        let attached = probes_among(
            Vec::new(),
            vec![lamella_probe::PassedOver {
                vendor_id: 0x303A,
                product_id: 0x1001,
                serial: Some(C6.to_owned()),
                product: None,
                interface_name: None,
                port_id: None,
            }],
        );
        for serial in [C6.to_owned(), C6.to_lowercase()] {
            let found = probe_named(&serial, &attached);
            assert!(matches!(found, Ok((ProbeKind::EspUsbJtag, 0x1001))), "{serial}: {:?}", found.err());
        }
    }

    /// **A CONTROLLER REACHES ITS OWN CHIP, AND THE CHIP IS REACHED THROUGH IT ALONE.** A board with no
    /// Espressif chip this debugger reaches is refused with the controller, and an ESP32-C6's or an
    /// ESP32-S31's board with another probe, each before anything is opened; with no board named, the
    /// probe alone decides.
    #[test]
    fn a_probe_and_a_board_that_cannot_be_one_pairing_are_refused() {
        let micro_bit = plan(C6, Some("bbc-micro-bit-v1"), "program.elf", true);
        let reason = check_the_pairing(&micro_bit, true).expect_err("the controller with a micro:bit");
        assert!(
            reason.contains("not bbc-micro-bit-v1") && reason.contains("Nothing was written"),
            "{reason}"
        );
        let pico = plan(C6, Some("raspberrypi-pico"), "program.elf", true);
        assert!(check_the_pairing(&pico, true).is_err(), "the controller with a Pico");

        for (board, chip) in [(C6_BOARD, "an ESP32-C6"), (S31_BOARD, "an ESP32-S31")] {
            let other_probe = plan("E660C0D1A2B3C4D5", Some(board), "program.elf", true);
            let reason = check_the_pairing(&other_probe, false).expect_err("the board with a CMSIS-DAP probe");
            assert!(
                reason.contains(board)
                    && reason.contains(chip)
                    && reason.contains("E660C0D1A2B3C4D5")
                    && reason.contains("\"probe:\""),
                "{reason}"
            );
            assert_eq!(check_the_pairing(&other_probe, true), Ok(()), "{board} with its controller");
        }

        let unnamed = plan(C6, None, "program.elf", true);
        assert_eq!(check_the_pairing(&unnamed, true), Ok(()));
        assert_eq!(check_the_pairing(&unnamed, false), Ok(()));
        assert_eq!(check_the_pairing(&micro_bit, false), Ok(()), "a micro:bit with another probe");
    }

    /// **ONLY A 32-BIT RISC-V ELF IS TAKEN.** An assembly, and an ELF for another machine, are refused
    /// by the header alone, naming the program and the named board's chip, or, with no board named, an
    /// Espressif chip.
    #[test]
    fn only_a_32_bit_risc_v_elf_is_debugged_on_the_chip() {
        let dir = scratch("programs");
        let checked = |name: &str, bytes: &[u8], board: Option<&str>| {
            check_program(&plan(C6, board, &file(&dir, name, bytes), true))
        };
        assert_eq!(checked("riscv.elf", &elf_header(EM_RISCV), Some(S31_BOARD)), Ok(()));
        let reason = checked("arm.elf", &elf_header(40), Some(S31_BOARD)).expect_err("an Arm ELF");
        assert!(reason.contains("arm.elf") && reason.contains("32-bit RISC-V") && reason.contains("an ESP32-S31"), "{reason}");
        let mut wide = elf_header(EM_RISCV);
        wide[4] = 2;
        let reason = checked("riscv64.elf", &wide, Some(C6_BOARD)).expect_err("a 64-bit ELF");
        assert!(reason.contains("32-bit RISC-V") && reason.contains("an ESP32-C6"), "{reason}");
        let reason = checked("App.dll", b"MZ\x90\x00 and the rest of an assembly", None).expect_err("an assembly");
        assert!(
            reason.contains("App.dll") && reason.contains("is an assembly") && reason.contains("an Espressif chip"),
            "{reason}"
        );
        let short = checked("short.elf", b"\x7fELF", None).expect_err("shorter than a header");
        assert!(short.contains("could not read") && short.contains("short.elf"), "{short}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **THE ARM REFUSES A PROGRAM THE CHIP CANNOT RUN BEFORE IT OPENS ANYTHING.** A program that is not
    /// the chip's, for an attach as for a write, and for a write one the chip cannot boot directly from
    /// its flash, are refused before the controller is looked for: these run with no controller
    /// attached, and a look for one would fail in other words.
    #[test]
    fn the_arm_refuses_a_program_the_chip_cannot_run_before_it_opens_anything() {
        let dir = scratch("arm");
        let arm = file(&dir, "attach-arm.elf", &elf_header(40));
        let attach = plan(C6, Some(C6_BOARD), &arm, true);
        let reason = backend(&attach, by_address()).map(|_| ()).expect_err("an Arm ELF");
        assert!(reason.contains("32-bit RISC-V"), "{reason}");

        let linked = lamella_elf::write_executable(lamella_elf::Machine::RiscV, &[0x13, 0, 0, 0], 0, 0x4200_0000);
        let program = file(&dir, "linked-low.elf", &linked);
        let write = plan(C6, Some(C6_BOARD), &program, false);
        let reason = backend(&write, by_address()).map(|_| ()).expect_err("a program the ROM does not enter");
        assert!(
            reason.contains("linked-low.elf") && reason.contains("0x42000008") && reason.contains("Nothing was written"),
            "{reason}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **AN ATTACH LAYS NOTHING OUT.** It takes the program on the chip as it is, whatever boot it was
    /// written for -- here one linked to run in RAM -- so the image builder's rules are a write's alone.
    #[test]
    fn an_attach_is_not_held_to_the_image_builder_s_rules_and_a_write_is() {
        let dir = scratch("image");
        let in_ram = lamella_elf::write_executable(lamella_elf::Machine::RiscV, &[0x13, 0, 0, 0], 0, 0x4087_0000);
        let program = file(&dir, "in-ram.elf", &in_ram);
        assert_eq!(image_for(&plan(C6, Some(C6_BOARD), &program, true)), Ok(None));
        let refused = image_for(&plan(C6, Some(C6_BOARD), &program, false)).expect_err("a write of it");
        assert!(refused.contains("in-ram.elf") && refused.contains("Nothing was written"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A linked 32-bit RISC-V program entered at `entry`, with each of `segments` loaded where it
    /// runs: the ELF header, one program header for each segment, then the segments' bytes in order.
    fn riscv_elf(entry: u32, segments: &[(u32, &[u8])]) -> Vec<u8> {
        const HEADER: usize = 52;
        const PROGRAM_HEADER: usize = 32;
        let word = |value: usize| u32::try_from(value).expect("a 32-bit field");
        let half = |value: usize| u16::try_from(value).expect("a 16-bit field");
        let mut elf = vec![0u8; HEADER + PROGRAM_HEADER * segments.len()];
        elf[..7].copy_from_slice(&[0x7F, b'E', b'L', b'F', 1, 1, 1]);
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&EM_RISCV.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..28].copy_from_slice(&entry.to_le_bytes());
        elf[28..32].copy_from_slice(&word(HEADER).to_le_bytes());
        elf[40..42].copy_from_slice(&half(HEADER).to_le_bytes());
        elf[42..44].copy_from_slice(&half(PROGRAM_HEADER).to_le_bytes());
        elf[44..46].copy_from_slice(&half(segments.len()).to_le_bytes());
        for (index, (address, bytes)) in segments.iter().enumerate() {
            let at = HEADER + PROGRAM_HEADER * index;
            let (offset, length) = (word(elf.len()), word(bytes.len()));
            for (field, value) in [(0, 1), (4, offset), (8, *address), (12, *address), (16, length), (20, length)] {
                elf[at + field..at + field + 4].copy_from_slice(&value.to_le_bytes());
            }
            elf.extend_from_slice(bytes);
        }
        elf
    }

    /// `j .` at the address the ESP32-C6's ROM enters a program that runs in place from the flash.
    const AT_THE_C6_ENTRY: (u32, &[u8]) = (0x4200_0008, &[0x6F, 0, 0, 0]);

    /// **A LAUNCH THAT WRITES NAMES ITS BOARD**, because the image is laid out for the board's flash:
    /// its size bounds the image, and its mode and clock go in the header of an image the ROM loads.
    /// So a write with no board named is refused before anything is opened, saying so, and an attach
    /// with no board named lays nothing out and is not refused for it.
    #[test]
    fn a_launch_that_writes_names_its_board_because_the_image_is_laid_out_for_its_flash() {
        let dir = scratch("unnamed");
        let program = file(&dir, "program.elf", &riscv_elf(0x4200_0008, &[AT_THE_C6_ENTRY]));
        let refused = image_for(&plan(C6, None, &program, false)).expect_err("a write that names no board");
        assert!(
            refused.contains("program.elf") && refused.contains("names no board") && refused.contains("Nothing was written"),
            "{refused}"
        );
        let reason = backend(&plan(C6, None, &program, false), by_address()).map(|_| ()).expect_err("before anything is opened");
        assert_eq!(reason, refused);
        assert_eq!(image_for(&plan(C6, None, &program, true)), Ok(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A PROGRAM THAT REACHES PAST THE BOARD's FLASH IS REFUSED BEFORE ANYTHING IS OPENED**: the
    /// ESP32-C6-DevKitC-1 has 8 MB of flash, and a segment at window address `0x4280_0000` would be
    /// written at flash offset `0x80_0000`, past its end.
    #[test]
    fn a_program_past_the_boards_flash_is_refused_before_anything_is_opened() {
        let dir = scratch("past");
        let past = riscv_elf(0x4200_0008, &[AT_THE_C6_ENTRY, (0x4280_0000, &[0x13, 0, 0, 0])]);
        let program = file(&dir, "past.elf", &past);
        let reason = backend(&plan(C6, Some(C6_BOARD), &program, false), by_address()).map(|_| ()).expect_err("past the flash");
        assert!(
            reason.contains("past.elf") && reason.contains("0x800004") && reason.contains("0x800000") && reason.contains("Nothing was written"),
            "{reason}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A LAUNCH WRITES THE IMAGE `lamella flash` WRITES**: for the same program on the same board, the
    /// debugger's image is, byte for byte, the one `lamella flash` lays out, from the same offset. On the
    /// ESP32-C6's board the image starts at offset 0; on the ESP32-S31's it starts at `0x2000` with the
    /// chip's first stage, and the program it holds is entered at `0x4000_3008`.
    #[test]
    fn a_launch_writes_the_image_lamella_flash_writes_for_its_board() {
        let dir = scratch("same");
        let code: &[u8] = &[0x13, 0, 0, 0, 0x6F, 0, 0, 0];
        for (board, entry, offset) in [(C6_BOARD, 0x4200_0008, 0), (S31_BOARD, 0x4000_3008, 0x2000)] {
            let elf = riscv_elf(entry, &[(entry, code), (entry + 0xFF8, &[0xAA; 8])]);
            let program = file(&dir, &format!("{board}.elf"), &elf);
            let image = image_for(&plan(C6, Some(board), &program, false)).expect("laid out").expect("a write lays out");
            let row = lamella_flash_routes::programmer_for(board).expect("the board is routed");
            let placement = lamella_flash_routes::placement::placement_for(
                row,
                row.programmer,
                lamella_flash_routes::placement::BootloaderChoice::Keep,
            )
            .expect("placed");
            let prepared =
                lamella_flash_routes::prepare_image(std::path::Path::new(&program), row, row.programmer, &placement)
                    .expect("lamella flash lays it out");
            assert_eq!((image.flash_offset, &image.bytes), (placement.base(), &prepared.bytes), "{board}");
            assert_eq!((image.flash_offset, image.entry), (offset, entry), "{board}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A PROGRAM LINKED FOR THE ESP32-C6 IS REFUSED FOR THE ESP32-S31's BOARD BEFORE ANYTHING IS
    /// OPENED**, in the image builder's words: the S31's first stage enters a program at `0x4000_3008`,
    /// and this one starts where the C6's ROM enters one.
    #[test]
    fn a_program_linked_for_the_c6_is_refused_for_the_s31s_board_before_anything_is_opened() {
        let dir = scratch("c6-on-s31");
        let program = file(&dir, "c6.elf", &riscv_elf(0x4200_0008, &[AT_THE_C6_ENTRY]));
        let reason = backend(&plan(S31, Some(S31_BOARD), &program, false), by_address())
            .map(|_| ())
            .expect_err("a program linked for another chip");
        assert!(
            reason.contains("c6.elf")
                && reason.contains(S31_BOARD)
                && reason.contains("0x40003008")
                && reason.contains("Nothing was written"),
            "{reason}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **THE CHIP THE PROBE REACHES IS THE NAMED BOARD's CHIP**, or the session stops before anything is
    /// written: an ESP32-S31 behind the probe of a launch that names the ESP32-C6's board is refused,
    /// naming both chips and the board, and so is an ESP32-C6 behind the probe of the S31's board. With
    /// no board named, the session debugs the chip the probe reaches.
    #[test]
    fn the_chip_the_probe_reaches_is_the_named_boards_chip() {
        for attach in [false, true] {
            for (serial, board, chip, other) in [(C6, C6_BOARD, ESP32_C6, ESP32_S31), (S31, S31_BOARD, ESP32_S31, ESP32_C6)] {
                let named = plan(serial, Some(board), "program.elf", attach);
                assert_eq!(the_chip(&named, chip), Ok(chip), "{board} attach={attach}");
                let reason = the_chip(&named, other).expect_err("another chip behind the board's probe");
                assert!(
                    reason.contains(board)
                        && reason.contains(chip.name)
                        && reason.contains(other.name)
                        && reason.contains("Nothing was written"),
                    "{reason}"
                );
            }
        }
        for found in [ESP32_C6, ESP32_S31] {
            assert_eq!(the_chip(&plan(C6, None, "program.elf", true), found), Ok(found), "{}", found.name);
        }
    }

    /// **A LISTING OF A CHIP's CODE READS THE EXTENSIONS ITS ROW GIVES**: on an ESP32-S31, F, Zcb, Zcmp,
    /// Zcmt, Zba, Zbb and Zbs, and not Zbc; on an ESP32-C6, none beyond RV32IMAC.
    #[test]
    fn a_listing_of_a_chips_code_reads_the_extensions_its_row_gives() {
        assert_eq!(extensions(&ESP32_C6), lamella_debug_riscv::Extensions::default());
        assert_eq!(
            extensions(&ESP32_S31),
            lamella_debug_riscv::Extensions {
                f: true,
                zcb: true,
                zcmp: true,
                zcmt: true,
                zba: true,
                zbb: true,
                zbc: false,
                zbs: true,
            }
        );
    }

    /// **EVERY ESPRESSIF BOARD's ROUTE WRITES THE CHIP ITS PART NAMES.** The session checks the chip the
    /// probe reaches against the board's part, and lays the program out for the chip `lamella flash`
    /// writes the board as, so the two must be one chip on every board.
    #[test]
    fn every_espressif_boards_route_writes_the_chip_its_part_names() {
        let mut seen = Vec::new();
        for (board, _) in lamella_catalog::BOARDS {
            let board: &str = board;
            let Ok(planned) = ProbePlan::new(C6, Some(board), "program.elf", true) else { continue };
            let Some(chip) = chip_of(planned.part) else { continue };
            let row = lamella_flash_routes::programmer_for(board).unwrap_or_else(|why| panic!("{board}: {why}"));
            assert_eq!(row.programmer.esp_chip(), Some(chip), "{board}");
            seen.push(board);
        }
        assert!(seen.contains(&C6_BOARD) && seen.contains(&S31_BOARD), "{seen:?}");
    }
}
