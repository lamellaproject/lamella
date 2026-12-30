use std::cell::RefCell;
use std::rc::Rc;

use super::boards::{application, application_for, application_in_external_ram, bootloader, erased, factory, image, pattern as bytes_of, put, shipped, table, update, Entry};
use super::*;
use crate::region::outcome_line;
use lamella_esp_chip::{ESP32_P4, ESP32_S31, ESP32_S31_BOOT, ESP32_S31_JTAG_FLASH};
use lamella_esp_serial::model::{Event, Rom};
use lamella_esp_serial::{Command, ResetInto};
use lamella_esp_serial_host::PortError;
use lamella_flash_backend::{flash, Allow, Report, Verification, VerifyPolicy};
use lamella_serial_port::UsbIdentity;

/// The MAC address that the chip's eFuses hold.
const ITS_MAC: Mac = Mac([0x9C, 0xCC, 0x01, 0x43, 0xDD, 0xC8]);
/// Another chip's MAC address.
const ANOTHER_MAC: Mac = Mac([0x9C, 0xCC, 0x01, 0x00, 0x00, 0x01]);

/// The chips that the route writes.
const CHIPS: [&EspChip; 3] = [&ESP32_C6, &ESP32_S31, &ESP32_P4];

/// What happened to a board and what a person was told of it, in one order.
type Log = Rc<RefCell<Vec<String>>>;

/// A board on a serial port, with its chip's ROM.
struct Board {
    rom: Rom,
    log: Log,
    /// How many of the ROM's events the log has.
    seen: usize,
    /// The port goes away with the reset out of the ROM's loader.
    gone_with_the_reset: bool,
    /// The program sets the chip's USB up anew when it starts, which takes the port away after that reset.
    gone_with_the_program: bool,
}

impl Board {
    /// A board with `chip` and with `flash` behind it, running a program. The chip is of the third of its revisions, the one
    /// whose ROM leaves the flash without its supply on an ESP32-P4.
    fn new(chip: &EspChip, flash: Vec<u8>) -> Board {
        let revision = ((chip.revisions.first / 100) as u8, 2);
        Board { rom: Rom::new(chip, ITS_MAC.0, revision, flash), log: Log::default(), seen: 0, gone_with_the_reset: false, gone_with_the_program: false }
    }

    /// Puts what the ROM did since the last call into the log.
    fn note(&mut self) {
        for event in &self.rom.events[self.seen..] {
            self.log.borrow_mut().push(match event {
                Event::Reset(ResetInto::DownloadMode) => String::from("into the loader"),
                Event::Reset(ResetInto::Flash) => String::from("into the flash"),
                Event::Erased { offset, len } => format!("erase {offset:#x} {len:#x}"),
                Event::Written { offset, len } => format!("write {offset:#x} {len:#x}"),
            });
        }
        self.seen = self.rom.events.len();
    }
}

impl Port for Board {
    fn write(&mut self, bytes: &[u8]) -> Result<(), PortError> {
        self.rom.receive(bytes);
        self.note();
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], _timeout_ms: u32) -> Result<usize, PortError> {
        Ok(self.rom.send(buffer))
    }

    fn set_dtr(&mut self, on: bool) -> Result<(), PortError> {
        self.rom.set_dtr(on);
        self.note();
        Ok(())
    }

    fn set_rts(&mut self, on: bool) -> Result<(), PortError> {
        if self.gone_with_the_program && self.rom.runs() && self.rom.entered() > 0 {
            return Err(PortError::Signal { what: "RTS off", code: 1167 });
        }
        self.rom.set_rts(on);
        self.note();
        if self.gone_with_the_reset && self.rom.runs() && self.rom.entered() > 0 {
            return Err(PortError::Signal { what: "RTS on", code: 22 });
        }
        Ok(())
    }

    fn reopen(&mut self, _baud: u32) -> Result<(), PortError> {
        Ok(())
    }

    fn discard_buffers(&mut self) -> Result<(), PortError> {
        Ok(())
    }

    fn describe(&self) -> String {
        String::from("COM7 at 115200 baud")
    }
}

/// The route to `chip` behind `board`, chosen as `named`, on a board with as much flash as it has.
fn route<'s>(chip: &'static EspChip, board: Board, named: Option<Mac>) -> EspRomSerial<'s, Board> {
    let flash = FlashParams::serial_nor(board.rom.flash.len() as u32);
    EspRomSerial::new(board, chip, serial_route_facts(chip).unwrap(), Connector::ChipUsbSerial, flash, named)
}

/// What a write through the ROM came to: its report or its refusal, the board after it, and the log of both.
struct Written {
    report: Result<Report, String>,
    board: Board,
    log: Vec<String>,
}

/// Writes `image` to `board` as `lamella flash` does, its record giving the offset `stated`.
fn written(chip: &'static EspChip, board: Board, image: &[u8], stated: Option<u32>) -> Written {
    let log = Rc::clone(&board.log);
    let mut say = |line: &str| log.borrow_mut().push(format!("said: {line}"));
    let mut route = route(chip, board, Some(ITS_MAC)).saying(&mut say);
    let report = route.write(image, stated, &Allow::Any);
    let board = route.into_port();
    let log = board.log.borrow().clone();
    Written { report: report.map_err(|why| why.to_string()), board, log }
}

/// The refusal of `written`, which must have touched nothing and left the board as it was: its flash is `before`, and its
/// chip runs it.
fn refused(written: Written, before: &[u8]) -> String {
    let why = written.report.unwrap_err();
    assert!(why.ends_with("Nothing was erased."), "{why}");
    assert_eq!(written.log, ["into the loader", "into the flash"], "{why}");
    assert!(written.board.rom.flash == before && written.board.rom.runs(), "{why}");
    why
}

/// An image that `chip`'s ROM starts, of a little more than `len` bytes: its first stage's shape, a small image with more
/// behind it.
fn for_the_rom(chip: &EspChip, len: usize) -> Vec<u8> {
    let boot = chip.boot.unwrap();
    let ram = boot.image_ram.base;
    let mut whole = image(boot.chip_id, (chip.revisions.first, chip.revisions.last), ram, &[(ram, &bytes_of(64, 5))]);
    whole.extend(bytes_of(len, 11));
    whole
}

/// How often `rom` was asked `command`.
fn asked(rom: &Rom, command: Command) -> usize {
    rom.arguments(command).len()
}

/// **THE ROM NAMES THE CHIP BY THE MAC ADDRESS ITS eFUSES HOLD, AND NOTHING IS WRITTEN TO ASK IT.** The chip is asked once, and
/// goes on with its program when nothing follows.
#[test]
fn the_rom_names_the_chip_by_its_mac_and_nothing_is_written_to_ask_it() {
    for chip in CHIPS {
        let mut route = route(chip, Board::new(chip, erased(1 << 20)), Some(ITS_MAC));
        for _ in 0..2 {
            let identity = route.identify().unwrap();
            assert_eq!((identity.value, identity.what), (0x9CCC_0143_DDC8, MAC_SETTLES));
        }
        route.loader.let_go();
        let rom = route.into_port().rom;
        let read = Command::ReadReg as u8;
        assert_eq!(rom.opcodes(), [Command::Sync as u8, Command::GetSecurityInfo as u8, read, read, read], "{}", chip.name);
        assert!(rom.runs() && rom.entered() == 1);
    }
}

/// **A LOOK SAYS WHAT THE FLASH HOLDS AND CHANGES NOTHING**: the bootloader, each partition and the program that starts, on a board as it
/// was shipped, and what is missing on one whose flash is erased or whose program was.
#[test]
fn a_look_says_what_the_flash_holds_and_changes_nothing() {
    let chip = &ESP32_P4;
    let mut without_program = shipped(chip);
    put(&mut without_program, 0x1_0000, &[0xFF; 0x1000]);
    let partitions = [
        "bootloader: bootloader of ESP-IDF v5.5.2",
        "partition table: at 0x8000",
        "  \"nvs\" (0x9000 to 0xefff)",
        "  \"phy_init\" (0xf000 to 0xffff)",
        "  \"factory\" (0x10000 to 0x10ffff)",
        "  \"storage\" (0x110000 to 0x20ffff)",
    ];
    let starts = "starts: \"demo\" (version 1.2), from \"factory\" (0x10000 to 0x10ffff)";
    let nothing = "starts: nothing, for \"factory\" (0x10000 to 0x10ffff) holds no program for this chip";
    for (flash, told) in [
        (shipped(chip), [partitions.as_slice(), &[starts]].concat()),
        (without_program, [partitions.as_slice(), &[nothing]].concat()),
        (erased(1 << 20), vec!["bootloader: no bootloader", "partition table: none in use"]),
    ] {
        let mut route = route(chip, Board::new(chip, flash.clone()), Some(ITS_MAC));
        assert_eq!(route.look().unwrap(), told);
        let board = route.into_port();
        assert_eq!(*board.log.borrow(), ["into the loader", "into the flash"]);
        assert!(board.rom.flash == flash && board.rom.runs());
    }
}

/// **A CHIP THAT IS NOT THE ONE MEANT IS REFUSED BY WHAT IT SAYS OF ITSELF, AND GOES ON AS IT WAS**: another chip than the board
/// has, by both chips' names; one that reads another MAC address than the one its port was chosen by; and one of a revision that the
/// chip table does not describe, such as an ESP32-P4 of revision v1.3, whose memory is laid out in another order.
#[test]
fn a_chip_that_is_not_the_one_meant_is_refused_and_goes_on_as_it_was() {
    let before = shipped(&ESP32_C6);
    let image = for_the_rom(&ESP32_P4, 100);
    let why = refused(written(&ESP32_P4, Board::new(&ESP32_C6, before.clone()), &image, None), &before);
    assert!(why.contains("an ESP32-C6, and not an ESP32-P4") && why.contains("COM7"), "{why}");

    let before = shipped(&ESP32_P4);
    let mut other = Board::new(&ESP32_P4, before.clone());
    other.rom = Rom::new(&ESP32_P4, ANOTHER_MAC.0, (3, 2), before.clone());
    let why = refused(written(&ESP32_P4, other, &image, None), &before);
    assert!(why.contains("9C:CC:01:43:DD:C8") && why.contains("9C:CC:01:00:00:01"), "{why}");

    let mut older = Board::new(&ESP32_P4, before.clone());
    older.rom = Rom::new(&ESP32_P4, ITS_MAC.0, (1, 3), before.clone());
    let why = refused(written(&ESP32_P4, older, &image, None), &before);
    for part in ["ESP32-P4", "v1.3", "v3.0 to v3.99"] {
        assert!(why.contains(part), "{part}: {why}");
    }
}

/// **A CHIP WHOSE FLASH ENCRYPTION IS ON, AND ONE THAT ALLOWS ONLY ITS SECURE DOWNLOAD MODE, ARE REFUSED BEFORE ANYTHING IS ERASED**: the first
/// would decrypt a plain image into nonsense, though its digest matches, and on the second nothing can be checked. On a chip with secure
/// boot on the image is written, once the person was told that the chip starts only one that is signed.
#[test]
fn a_chip_with_flash_encryption_or_the_secure_download_mode_is_refused() {
    let before = shipped(&ESP32_P4);
    let image = for_the_rom(&ESP32_P4, 100);
    for (at, value, says) in [(4, 0b001, "flash encryption on"), (0, 0b100, "secure download mode")] {
        let mut board = Board::new(&ESP32_P4, before.clone());
        board.rom.security[at] = value;
        let written = written(&ESP32_P4, board, &image, None);
        let why = written.report.unwrap_err();
        assert!(why.contains(says) && why.ends_with("Nothing was erased."), "{why}");
        assert!(written.board.rom.flash == before && written.board.rom.runs());
    }
    let mut board = Board::new(&ESP32_P4, before);
    board.rom.security[0] = 0b001;
    let written = written(&ESP32_P4, board, &image, None);
    assert!(written.report.is_ok());
    let told: Vec<usize> = (0..written.log.len()).filter(|at| written.log[*at].contains("has secure boot on")).collect();
    let erase = written.log.iter().position(|line| line.starts_with("erase")).unwrap();
    assert!(matches!(told.as_slice(), [told] if *told < erase), "{:?}", written.log);
}

/// **AN IMAGE THAT THE ROM STARTS IS WRITTEN AT THE OFFSET IT BOOTS FROM, AND CHECKED BY THE ROM's DIGEST**, in one visit of the
/// loader: the sectors the image takes are erased and no more, the report says what the write was checked by, and the chip is started.
#[test]
fn an_image_that_the_rom_starts_is_written_where_it_boots_from_and_checked_by_its_digest() {
    for chip in CHIPS {
        let image = for_the_rom(chip, 0x1_5001);
        let at = chip.boot.unwrap().flash_offset as usize;
        let written = written(chip, Board::new(chip, bytes_of(1 << 20, 1)), &image, None);
        let report = written.report.unwrap();
        assert_eq!((report.identity.value, report.base as usize, report.bytes), (ITS_MAC.value(), at, image.len()));
        assert_eq!((report.verification, report.held), (Verification::Digest("the chip's ROM"), false));
        let rom = written.board.rom;
        assert!(rom.flash[at..at + image.len()] == image, "{}", chip.name);
        let end = (at + image.len()).next_multiple_of(0x1000);
        assert!(rom.flash[at + image.len()..end].iter().all(|byte| *byte == 0xFF), "erased behind the image");
        let untouched = bytes_of(1 << 20, 1);
        assert!(rom.flash[..at] == untouched[..at] && rom.flash[end..] == untouched[end..], "{}: nothing else", chip.name);
        assert!(rom.runs() && rom.entered() == 1, "{:?}", written.log);
        assert_eq!(asked(&rom, Command::SpiAttach), 1, "one visit attaches the flash once");
        assert!(written.log.contains(&format!("erase {at:#x} {:#x}", end - at)), "{:?}", written.log);
    }
}

/// **WHAT THE FLASH HOLDS ALREADY IS NOT WRITTEN AGAIN**: the same image erases nothing and is reported as held, and an image that differs
/// in one byte has the 64 KiB block of that byte written, and no other.
#[test]
fn what_the_flash_holds_already_is_not_written_again() {
    let chip = &ESP32_P4;
    let mut flash = erased(2 << 20);
    let image = for_the_rom(chip, 0xC_0000);
    put(&mut flash, 0x2000, &image);
    let again = written(chip, Board::new(chip, flash.clone()), &image, None);
    assert!(again.report.unwrap().held);
    assert_eq!(again.log, ["into the loader", "into the flash"]);

    let mut changed = image.clone();
    changed[0x5_1234] ^= 1;
    let written = written(chip, Board::new(chip, flash), &changed, None);
    assert!(!written.report.unwrap().held);
    assert!(written.board.rom.flash[0x2000..0x2000 + changed.len()] == changed);
    assert_eq!(
        written.log,
        [
            "into the loader",
            "said: Erasing the program area of flash...",
            "erase 0x50000 0x10000",
            "write 0x50000 0x8000",
            "write 0x58000 0x8000",
            "said: Writing flash: 65536 of 65536 bytes.",
            "said: Flash complete",
            "into the flash"
        ]
    );
}

/// **AN IMAGE THAT IS NEW IS NOT COMPARED PIECE BY PIECE FIRST**: where the flash holds none of the few pieces that are asked for, at most
/// eight of them spread over the image, the others are not asked, and the whole image is one write.
#[test]
fn an_image_that_is_new_is_not_compared_piece_by_piece_first() {
    let chip = &ESP32_P4;
    let image = for_the_rom(chip, 0x18_0000);
    let written = written(chip, Board::new(chip, erased(4 << 20)), &image, None);
    assert!(written.report.is_ok());
    let rom = written.board.rom;
    assert_eq!(asked(&rom, Command::SpiFlashMd5), 3 + 7 + 1, "one block three times, every fourth of 25 pieces, then the image");
    assert_eq!(asked(&rom, Command::FlashDeflBegin), 1);
}

/// **A FLASH THAT DOES NOT TAKE A BYTE FAILS THE WRITE, NAMING BOTH DIGESTS**, and the chip is not started: what it holds is not whole.
#[test]
fn a_flash_that_does_not_take_a_byte_fails_the_write() {
    let chip = &ESP32_P4;
    let image = for_the_rom(chip, 5000);
    let mut board = Board::new(chip, erased(1 << 20));
    let at = 0x2000 + image.iter().rposition(|byte| byte & 1 == 1).unwrap();
    board.rom.stuck = Some(at);
    let written = written(chip, board, &image, None);
    let failed = written.report.unwrap_err();
    let digest = String::from_utf8(lamella_esp_serial::md5_hex(&image)).unwrap();
    assert!(failed.contains("the flash does not hold the image") && failed.ends_with(HALF_WRITTEN), "{failed}");
    assert!(image.len() % 4 != 0 || failed.contains(&digest), "{failed}");
    assert!(!written.board.rom.runs(), "{:?}", written.log);
}

/// **A CHIP THAT NEVER COMES INTO ITS LOADER, AND ONE THAT GOES QUIET BEFORE THE WRITE, ARE REPORTED WITH NOTHING ERASED**; one that goes quiet in
/// the middle of the write is not, and is not started either.
#[test]
fn a_chip_that_does_not_answer_is_reported_for_what_it_did() {
    let chip = &ESP32_P4;
    let image = for_the_rom(chip, 0x3000);
    let mut board = Board::new(chip, erased(1 << 20));
    board.rom.deaf = true;
    let why = written(chip, board, &image, None).report.unwrap_err();
    assert!(why.contains("download mode") && why.ends_with("Nothing was erased."), "{why}");
    let whole = written(chip, Board::new(chip, erased(1 << 20)), &image, None).board.rom;
    let first = |command: Command| whole.opcodes().iter().position(|opcode| *opcode == command as u8).unwrap();
    for quiet in [Command::ReadReg, Command::WriteReg, Command::SpiAttach, Command::SpiFlashMd5, Command::ReadFlash] {
        let mut board = Board::new(chip, erased(1 << 20));
        board.rom.quiet_after = Some(first(quiet));
        let written = written(chip, board, &image, None);
        let why = written.report.unwrap_err();
        assert!(why.contains(quiet.name()) && why.ends_with("Nothing was erased."), "{quiet:?}: {why}");
        assert!(written.board.rom.runs(), "{quiet:?}: it goes on with its program: {:?}", written.log);
    }
    let mut board = Board::new(chip, erased(1 << 20));
    board.rom.quiet_after = Some(first(Command::FlashDeflBegin) + 1);
    let written = written(chip, board, &image, None);
    let why = written.report.unwrap_err();
    assert!(why.contains("FLASH_DEFL_DATA") && why.ends_with(HALF_WRITTEN), "{why}");
    assert!(!written.log.contains(&String::from("into the flash")), "{:?}", written.log);
}

/// **A BOARD WHOSE CHIP DOES NOT READ ITS FLASH IS REFUSED FOR THAT, NOT FOR WHAT THE NOISE LOOKS LIKE**, whatever the image is, with nothing erased,
/// and its program goes on.
#[test]
fn a_board_whose_chip_does_not_read_its_flash_is_refused_for_that() {
    for chip in CHIPS {
        for image in [application(chip, "blink", "7", 0x5000), for_the_rom(chip, 0x3000)] {
            let before = shipped(chip);
            let mut board = Board::new(chip, before.clone());
            board.rom.flash_is_dead = true;
            let why = refused(written(chip, board, &image, None), &before);
            assert!(why.contains("worked out different MD5s") && why.contains("off its power"), "{}: {why}", chip.name);
        }
    }
}

/// **A BOARD WHOSE PROGRAM LEFT A WATCHDOG RUNNING IS WRITTEN WHOLE**: the watchdog would reset the chip in the middle of the write, because the
/// reset into the loader does not stop it.
#[test]
fn a_board_whose_program_left_a_watchdog_running_is_written_whole() {
    for chip in CHIPS {
        let mut board = Board::new(chip, shipped(chip));
        board.rom.leave_the_watchdog_running(9);
        let program = application(chip, "blink", "7", 0x5000);
        let written = written(chip, board, &program, None);
        assert!(written.report.is_ok(), "{}: {:?}", chip.name, written.report);
        assert!(written.board.rom.flash[0x1_0000..][..program.len()] == program, "{}", chip.name);
        assert_eq!(written.board.rom.entered(), 1, "{}: {:?}", chip.name, written.log);
    }
}

/// **A PORT THAT FAILS DURING THE RESET THAT STARTS THE IMAGE STILL REPORTS THE WRITE AS VERIFIED**,
/// and says what to do if the program does not run.
#[test]
fn a_port_failing_in_the_closing_reset_reports_the_verified_write() {
    let mut board = Board::new(&ESP32_P4, erased(1 << 20));
    board.gone_with_the_reset = true;
    let failed = written(&ESP32_P4, board, &for_the_rom(&ESP32_P4, 64), None).report.unwrap_err();
    for part in ["was written", "MD5", "matched", "RESET"] {
        assert!(failed.contains(part), "{part}: {failed}");
    }
}

/// **A PROGRAM THAT TAKES THE PORT AWAY WHEN IT STARTS IS NO FAILURE**: it sets the chip's USB up anew, and the chip was reset before that.
#[test]
fn a_program_that_takes_the_port_away_when_it_starts_is_no_failure() {
    for chip in CHIPS {
        let mut board = Board::new(chip, shipped(chip));
        board.gone_with_the_program = true;
        let written = written(chip, board, &application(chip, "blink", "7", 0x5000), None);
        assert!(written.report.is_ok(), "{}: {:?}", chip.name, written.report);
        assert!(written.board.rom.runs() && written.log.last().unwrap() == "into the flash", "{:?}", written.log);
    }
}

/// **AN ESP-IDF APPLICATION GOES INTO THE PARTITION THAT THE BOARD's BOOTLOADER STARTS, AND EVERYTHING ELSE STAYS**: the bootloader, the
/// partition table and the other partitions are byte for byte as before, on each chip, and the person is told where it goes before the
/// first erase.
#[test]
fn an_esp_idf_application_goes_into_the_partition_that_the_bootloader_starts() {
    for chip in CHIPS {
        let before = shipped(chip);
        let program = application(chip, "blink", "7", 0x2_3000);
        let written = written(chip, Board::new(chip, before.clone()), &program, None);
        let report = written.report.unwrap();
        assert_eq!((report.base, report.bytes), (0x1_0000, program.len()), "{}", chip.name);
        let rom = written.board.rom;
        assert!(rom.flash[0x1_0000..0x1_0000 + program.len()] == program);
        assert!(rom.flash[..0x1_0000] == before[..0x1_0000], "{}: in front of it", chip.name);
        let end = (0x1_0000 + program.len()).next_multiple_of(0x1000);
        assert!(rom.flash[end..] == before[end..], "{}: behind it", chip.name);
        assert!(rom.runs());
        let told = written.log.iter().position(|line| line.contains("The program goes into the partition \"factory\"")).unwrap();
        let erase = written.log.iter().position(|line| line.starts_with("erase")).unwrap();
        assert!(told < erase, "{:?}", written.log);
        assert!(written.log[told].contains("in place of \"demo\" (version 1.2)"), "{:?}", written.log);
    }
}

/// **WHAT A BOARD's FLASH HOLDS DOES NOT STOP A WRITE**: a look at it reads the first bytes of each sector, and the chip's USB port keeps an answer
/// back that has 64 bytes behind its last newline.
#[test]
fn a_board_is_written_whatever_the_look_at_its_flash_reads() {
    for chip in CHIPS {
        let mut before = shipped(chip);
        put(&mut before, 0x9000, b"note\nsettings");
        let program = application(chip, "blink", "7", 0x5000);
        let written = written(chip, Board::new(chip, before.clone()), &program, None);
        assert_eq!(written.report.unwrap().base, 0x1_0000, "{}", chip.name);
        let rom = written.board.rom;
        assert!(rom.flash[..0x1_0000] == before[..0x1_0000] && rom.flash[0x1_0000..][..program.len()] == program, "{}", chip.name);
    }
}

/// **A PROGRAM THAT RUNS FROM EXTERNAL RAM GOES INTO THE PARTITION TOO**, through the ROM and over JTAG, though it has no part in the flash
/// window: the bootloader and the table stay.
#[test]
fn a_program_that_runs_from_external_ram_goes_into_the_partition_too() {
    for (chip, external) in [(&ESP32_S31, 0x5000_0000), (&ESP32_P4, 0x4800_0000)] {
        let before = shipped(chip);
        let program = application_in_external_ram(chip, external, "blink", "7", 0x5000);
        let through_the_rom = written(chip, Board::new(chip, before.clone()), &program, None);
        assert_eq!(through_the_rom.report.unwrap().base, 0x1_0000, "{}", chip.name);
        assert!(through_the_rom.board.rom.flash[..0x1_0000] == before[..0x1_0000], "{}", chip.name);
        if chip.flash.is_some() {
            let over = over_jtag(chip, before.clone(), &program, None);
            assert_eq!(over.report.unwrap().base, 0x1_0000, "{}", chip.name);
            assert!(over.chip.flash[..0x1_0000] == before[..0x1_0000], "{}", chip.name);
        }
    }
}

/// **THE BOARD's OWN TABLE DECIDES WHERE A PROGRAM GOES**, on a board whose project moved the table to `0x10000`, where another project has
/// its program, and on one with several programs, where the bootloader's record says which one starts.
#[test]
fn the_boards_own_table_decides_where_a_program_goes() {
    let chip = &ESP32_P4;
    let program = application(chip, "blink", "7", 0x5000);
    let mut moved = shipped(chip);
    put(&mut moved, 0x8000, &[0xFF; 0x1000]);
    let entries: [Entry; 2] = [("nvs", 1, 2, 0x1_1000, 0x6000), ("factory", 0, 0, 0x2_0000, 0x8_0000)];
    put(&mut moved, 0x1_0000, &table(&entries));
    let mut several = shipped(chip);
    let entries: [Entry; 4] = [
        ("otadata", 1, 0, 0xD000, 0x2000),
        ("factory", 0, 0, 0x1_0000, 0x10_0000),
        ("ota_0", 0, 0x10, 0x11_0000, 0x10_0000),
        ("ota_1", 0, 0x11, 0x21_0000, 0x10_0000),
    ];
    put(&mut several, 0x8000, &table(&entries));
    put(&mut several, 0xD000, &update(1, 2));
    put(&mut several, 0xE000, &update(2, 2));
    for (before, at) in [(moved, 0x2_0000), (several, 0x21_0000)] {
        let written = written(chip, Board::new(chip, before.clone()), &program, None);
        assert_eq!(written.report.unwrap().base as usize, at);
        let end = (at + program.len()).next_multiple_of(0x1000);
        let after = written.board.rom.flash;
        assert!(after[at..at + program.len()] == program);
        assert!(after[..at] == before[..at] && after[end..] == before[end..], "{at:#x}: everything else stays");
    }
}

/// **A PROGRAM THAT HAS NO PLACE ON THE BOARD IS REFUSED, AND THE BOARD GOES ON AS IT WAS**: an application on a board with no
/// bootloader, one that is too long for its partition, one built for other revisions of the chip, and one whose record gives another offset.
#[test]
fn a_program_that_has_no_place_on_the_board_is_refused_and_the_board_goes_on() {
    let chip = &ESP32_P4;
    let program = application(chip, "blink", "7", 0x5000);
    let bare = erased(1 << 20);
    let why = refused(written(chip, Board::new(chip, bare.clone()), &program, None), &bare);
    assert!(why.contains("has no bootloader at 0x2000"), "{why}");

    let mut small = erased(1 << 20);
    put(&mut small, 0x2000, &bootloader(chip, "v5.5.2"));
    put(&mut small, 0x8000, &table(&factory(0x4000)));
    let why = refused(written(chip, Board::new(chip, small.clone()), &program, None), &small);
    assert!(why.contains("\"factory\"") && why.contains("holds 16384 B"), "{why}");

    let before = shipped(chip);
    let older = application_for(chip, (0, 199), "blink", "7", 0x5000);
    let why = refused(written(chip, Board::new(chip, before.clone()), &older, None), &before);
    assert!(why.contains("the revisions v0.0 to v1.99 of the ESP32-P4") && why.contains("v3.2"), "{why}");

    let why = refused(written(chip, Board::new(chip, before.clone()), &program, Some(0x2_0000)), &before);
    assert!(why.contains("belongs at 0x20000") && why.contains("starts it from 0x10000"), "{why}");
    assert!(written(chip, Board::new(chip, before), &program, Some(0x1_0000)).report.is_ok());
}

/// **AN IMAGE THAT TAKES THE BOOTLOADER's PLACE SAYS SO BEFORE THE FIRST ERASE**: what is lost, with the name of the program that will not start
/// then, and how to have it back. Written again over itself, it says nothing.
#[test]
fn an_image_that_takes_the_bootloaders_place_says_so_before_the_first_erase() {
    let chip = &ESP32_S31;
    let mut image = for_the_rom(chip, 0x2000);
    put(&mut image, 0x1000, &0xAEDB_041D_u32.to_le_bytes().repeat(2));
    let first = written(chip, Board::new(chip, shipped(chip)), &image, None);
    assert!(first.report.is_ok());
    let told = &first.log[1];
    for part in ["said: This replaces the bootloader of ESP-IDF v5.5.2 at 0x2000", "\"demo\" (version 1.2)", "flash its project again"] {
        assert!(told.contains(part), "{part}: {told}");
    }
    assert!(first.log[2..].iter().any(|line| line.starts_with("erase")), "{:?}", first.log);
    let mut changed = image.clone();
    *changed.last_mut().unwrap() ^= 1;
    let second = written(chip, Board::new(chip, first.board.rom.flash), &changed, None);
    assert!(second.report.is_ok() && !second.log.iter().any(|line| line.contains("This replaces")), "{:?}", second.log);
}

/// **A PROGRAM THAT THE ROM LOADS IS NO BOOTLOADER**, with the partition table of an earlier project still in the flash: another one takes its place with
/// nothing said, and a program for a bootloader is refused, since nothing there would start it.
#[test]
fn a_program_that_the_rom_loads_is_no_bootloader() {
    for chip in CHIPS {
        let first = written(chip, Board::new(chip, shipped(chip)), &for_the_rom(chip, 0x2000), None);
        assert!(first.report.is_ok() && first.log[1].contains("This replaces the bootloader"), "{}: {:?}", chip.name, first.log);
        let second = written(chip, Board::new(chip, first.board.rom.flash), &for_the_rom(chip, 0x2400), None);
        assert!(second.report.is_ok() && !second.log.iter().any(|line| line.starts_with("said: This")), "{}: {:?}", chip.name, second.log);
        let before = second.board.rom.flash;
        let program = application(chip, "blink", "7", 0x5000);
        let why = refused(written(chip, Board::new(chip, before.clone()), &program, None), &before);
        assert!(why.contains("this board's flash has no bootloader at"), "{}: {why}", chip.name);
    }
}

/// A region named `code` of `len` bytes at `base`, whose directory is its first sector.
fn region(base: u32, len: usize, seed: u32) -> RegionSpan {
    let bytes = bytes_of(len, seed);
    RegionSpan {
        name: String::from("code"),
        base,
        sha256: lamella_pe::sha256::sha256(&bytes),
        bytes,
        header: 0x1000,
        notices: Vec::new(),
    }
}

/// What a write of `image` and `regions` to `board` came to, and the board and its log after it.
fn with_regions(board: Board, image: Option<&[u8]>, regions: &[RegionSpan]) -> (Result<RegionsReport, String>, Board, Vec<String>) {
    let mut route = route(&ESP32_P4, board, Some(ITS_MAC));
    let report = route.write_regions(image, None, regions, &Allow::Any);
    let board = route.into_port();
    let log = board.log.borrow().clone();
    (report.map_err(|why| why.to_string()), board, log)
}

/// **A REGION IS WRITTEN BEFORE THE IMAGE, ITS DIRECTORY ERASED FIRST AND WRITTEN LAST, IN ONE VISIT WITH IT**, and a region that the flash holds is
/// left as it is.
#[test]
fn a_region_is_written_before_the_image_with_its_directory_first_and_last() {
    let program = application(&ESP32_P4, "blink", "7", 0x5000);
    let code = region(0x30_0000, 0x1_2000, 21);
    let (report, board, log) = with_regions(Board::new(&ESP32_P4, shipped(&ESP32_P4)), Some(&program), &[code.clone()]);
    let report = report.unwrap();
    assert_eq!(report.regions, [(String::from("code"), RegionOutcome::Written { sectors: 18, bytes: 0x1_2000 })]);
    assert_eq!(report.image.unwrap().base, 0x1_0000);
    assert!(board.rom.flash[0x30_0000..0x31_2000] == code.bytes && board.rom.flash[0x1_0000..][..program.len()] == program);
    assert_eq!(
        log[..9],
        [
            "into the loader",
            "erase 0x300000 0x1000",
            "write 0x300000 0x1000",
            "erase 0x301000 0x11000",
            "write 0x301000 0x8000",
            "write 0x309000 0x8000",
            "write 0x311000 0x1000",
            "erase 0x300000 0x1000",
            "write 0x300000 0x1000",
        ]
    );
    assert!(log[9].starts_with("erase 0x10000"), "then the image: {log:?}");
    assert_eq!(board.rom.entered(), 1);

    let (report, _, log) = with_regions(Board::new(&ESP32_P4, board.rom.flash), Some(&program), &[code]);
    let report = report.unwrap();
    assert!(report.image.unwrap().held && report.regions[0].1 == RegionOutcome::Held);
    assert!(outcome_line("code", &report.regions[0].1).contains("already holds it"));
    assert_eq!(log, ["into the loader", "into the flash"]);
}

/// **A REGION's WRITE THAT STOPS PART WAY LEAVES NO DIRECTORY**, wherever it stops, and the image is as it was.
#[test]
fn a_regions_write_that_stops_part_way_leaves_no_directory() {
    let before = shipped(&ESP32_P4);
    let code = region(0x30_0000, 0x1_2000, 21);
    let (_, whole, _) = with_regions(Board::new(&ESP32_P4, before.clone()), None, &[code.clone()]);
    let opcodes = whole.rom.opcodes();
    let begins: Vec<usize> = (0..opcodes.len()).filter(|at| opcodes[*at] == Command::FlashDeflBegin as u8).collect();
    assert_eq!(begins.len(), 3, "the directory erased, the rest, the directory");
    for stop in begins[0] + 1..begins[2] {
        let mut board = Board::new(&ESP32_P4, before.clone());
        put(&mut board.rom.flash, 0x30_0000, &region(0x30_0000, 0x1_2000, 4).bytes);
        board.rom.quiet_after = Some(stop);
        let (report, board, _) = with_regions(board, None, &[code.clone()]);
        assert!(report.is_err());
        assert!(board.rom.flash[0x30_0000..0x30_1000].iter().all(|byte| *byte == 0xFF), "stopped after {stop} requests");
        assert!(board.rom.flash[..0x30_0000] == before[..0x30_0000]);
    }
}

/// **A CHIP THAT THE CALLER MAY NOT WRITE IS REFUSED BEFORE ITS FLASH IS LOOKED AT**, for an image and for regions, and goes on as it was.
#[test]
fn a_chip_that_the_caller_may_not_write_is_refused_and_goes_on() {
    let before = shipped(&ESP32_P4);
    let program = application(&ESP32_P4, "blink", "7", 0x5000);
    let another = Allow::Identities(vec![1]);
    for regions in [vec![], vec![region(0x30_0000, 0x1000, 1)]] {
        let mut route = route(&ESP32_P4, Board::new(&ESP32_P4, before.clone()), Some(ITS_MAC));
        let refused = match regions.as_slice() {
            [] => route.write(&program, None, &another).map(|_| ()),
            regions => route.write_regions(None, None, regions, &another).map(|_| ()),
        };
        assert!(matches!(refused, Err(FlashError::NotAllowed { .. })), "{refused:?}");
        let board = route.into_port();
        assert_eq!(*board.log.borrow(), ["into the loader", "into the flash"]);
        assert_eq!(asked(&board.rom, Command::ReadFlash), 0);
        assert!(board.rom.flash == before && board.rom.runs());
    }
}

/// **A REGION OVER A PARTITION OF THE BOARD's OWN TABLE IS REFUSED BY THE PARTITION's NAME, WITH NOTHING ERASED.**
#[test]
fn a_region_over_a_partition_is_refused_by_the_partitions_name() {
    let before = shipped(&ESP32_P4);
    let (report, board, log) = with_regions(Board::new(&ESP32_P4, before.clone()), None, &[region(0x20_F000, 0x2000, 1)]);
    let why = report.unwrap_err();
    assert!(why.contains("over the partition \"storage\"") && why.ends_with("Nothing was erased."), "{why}");
    assert_eq!(log, ["into the loader", "into the flash"]);
    assert!(board.rom.flash == before);
}

/// A serial port named `name`, of the USB device `usb` (vendor, product, serial number) if any.
fn port(name: &str, usb: Option<(u16, u16, Option<&str>)>) -> PortInfo {
    PortInfo {
        name: name.to_owned(),
        usb: usb.map(|(vendor_id, product_id, serial)| UsbIdentity {
            vendor_id,
            product_id,
            serial_number: serial.map(str::to_owned),
            product: None,
        }),
    }
}

/// A bridge to a UART, its USB-Serial-JTAG controller's port, and another chip's.
fn bench() -> [PortInfo; 4] {
    [
        port("COM1", None),
        port("COM3", Some((0x10C4, 0xEA60, Some("0001")))),
        port("COM7", Some((0x303A, 0x1001, Some("9C:CC:01:43:DD:C8")))),
        port("COM9", Some((0x303A, 0x1001, Some("9C:CC:01:00:00:01")))),
    ]
}

/// **THE PORT IS THE CONTROLLER's WHOSE USB SERIAL NUMBER IS THE MAC NAMED**, in either case or as a
/// probe's id; a name given is taken over the environment's, and the environment's when none is.
#[test]
fn the_port_is_the_controllers_whose_serial_is_the_mac_named() {
    let ports = bench();
    let com7 = Ok((String::from("COM7"), ITS_MAC));
    assert_eq!(serial_port_among(&ports, Some("9c:cc:01:43:dd:c8"), Selector::any()), com7);
    assert_eq!(serial_port_among(&ports, Some("probe:9C:CC:01:43:DD:C8"), Selector::by_serial("9C:CC:01:00:00:01")), com7);
    assert_eq!(serial_port_among(&ports, None, Selector::by_serial("9C:CC:01:00:00:01")), Ok((String::from("COM9"), ANOTHER_MAC)));
}

/// **WITH NOTHING NAMED, A SOLE CONTROLLER IS TAKEN AND SEVERAL ARE REFUSED, NAMING EACH**; another
/// vendor's port, and a port of no USB device, are no candidates.
#[test]
fn a_sole_controller_is_taken_and_several_are_refused_naming_each() {
    let ports = bench();
    assert_eq!(serial_port_among(&ports[..3], None, Selector::any()), Ok((String::from("COM7"), ITS_MAC)));
    let refused = serial_port_among(&ports, None, Selector::any()).unwrap_err();
    for part in ["9C:CC:01:43:DD:C8", "9C:CC:01:00:00:01", "LAMELLA_PROBE_SERIAL", "Nothing was written."] {
        assert!(refused.contains(part), "{part}: {refused}");
    }
}

/// **EACH WAY OF FINDING NO CHIP IS REFUSED, SAYING WHICH**: a MAC no controller carries, no
/// controller at all, a serial number that is no MAC address, and a controller with none.
#[test]
fn each_way_of_finding_no_chip_is_refused_saying_which() {
    let ports = bench();
    let missing = serial_port_among(&ports[..3], Some("9C:CC:01:00:00:02"), Selector::any()).unwrap_err();
    assert!(missing.contains("9C:CC:01:00:00:02") && missing.contains("Attached: 9C:CC:01:43:DD:C8."), "{missing}");
    let none = serial_port_among(&ports[..2], None, Selector::any()).unwrap_err();
    assert!(none.contains("303a:1001"), "{none}");
    let not_a_mac = serial_port_among(&[port("COM8", Some((0x303A, 0x1001, Some("ABC123"))))], None, Selector::any());
    assert!(not_a_mac.as_ref().unwrap_err().contains("ABC123, which is not a MAC address"), "{not_a_mac:?}");
    let unnamed = serial_port_among(&[port("COM8", Some((0x303A, 0x1001, None)))], None, Selector::any());
    assert!(unnamed.as_ref().unwrap_err().contains("no USB serial number"), "{unnamed:?}");
}

/// The flash the JTAG route's cases write: 64 KiB, so that a case can reach its end.
const FLASH: u32 = 0x1_0000;

/// A chip behind its USB-Serial-JTAG controller, as far as the JTAG route needs one: eFuses holding
/// `mac`, and a flash of [`FLASH`] bytes answering `id`, which erases to FFh and programs by clearing
/// bits as NOR flash does. It keeps each call, fails the one named in `fail`, and holds bit 0 of the
/// byte at `stuck` low.
struct Chip {
    mac: Mac,
    id: [u8; 3],
    flash: Vec<u8>,
    calls: Vec<String>,
    fail: Option<&'static str>,
    stuck: Option<usize>,
}

impl Chip {
    /// An ESP32-C6-DevKitC-1: [`ITS_MAC`], and the identification of the XM25QH64C its module carries,
    /// over a flash holding A5h.
    fn new() -> Self {
        Chip { mac: ITS_MAC, id: [0x20, 0x40, 0x17], flash: vec![0xA5; FLASH as usize], calls: Vec::new(), fail: None, stuck: None }
    }

    fn call(&mut self, call: String, name: &str) -> Result<(), String> {
        self.calls.push(call);
        if self.fail == Some(name) { Err(format!("the {name} failed")) } else { Ok(()) }
    }
}

impl JtagChip for Chip {
    fn mac(&mut self) -> Result<Mac, String> {
        self.call(String::from("mac"), "mac")?;
        Ok(self.mac)
    }

    fn flash_identification(&mut self) -> Result<[u8; 3], String> {
        self.call(String::from("identification"), "identification")?;
        Ok(self.id)
    }

    fn erase(&mut self, offset: u32, len: u32) -> Result<(), String> {
        self.call(format!("erase {offset:#x} {len:#x}"), "erase")?;
        assert_eq!((offset % SECTOR_SIZE, len % SECTOR_SIZE), (0, 0), "an erase of part of a sector");
        self.flash[offset as usize..(offset + len) as usize].fill(0xFF);
        Ok(())
    }

    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), String> {
        self.call(format!("program {offset:#x} {}", data.len()), "program")?;
        for (byte, new) in self.flash[offset as usize..].iter_mut().zip(data) {
            *byte &= new;
        }
        if let Some(at) = self.stuck {
            self.flash[at] &= !1;
        }
        Ok(())
    }

    fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), String> {
        self.call(format!("read {offset:#x} {}", out.len()), "read")?;
        out.copy_from_slice(&self.flash[offset as usize..offset as usize + out.len()]);
        Ok(())
    }

    fn run(&mut self) -> Result<(), String> {
        self.call(String::from("run"), "run")
    }

    fn describe(&self) -> String {
        String::from("the USB-Serial-JTAG controller 9C:CC:01:43:DD:C8")
    }
}

/// The JTAG route to `chip`'s flash, aimed at `named`.
fn jtag(chip: Chip, named: Option<Mac>) -> EspJtag<Chip> {
    EspJtag::new(chip, &ESP32_C6, ESP32_C6.boot.unwrap(), FLASH, named)
}

/// `route` writes `image` at the offset the C6's ROM boots from.
fn jtag_write(route: &mut EspJtag<Chip>, image: &[u8]) -> Result<lamella_flash_backend::Report, FlashError> {
    flash(route, &Image { bytes: image, base: 0 }, VerifyPolicy::ReadBack, &Allow::Any)
}

/// `len` bytes no two neighbours of which are equal.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|n| (n * 7 + 3) as u8).collect()
}

/// **THE JTAG ROUTE ERASES THE SECTORS THE IMAGE COVERS, PROGRAMS IT, READS EVERY BYTE BACK, AND ONLY
/// THEN STARTS THE CHIP**: the chip names itself by its eFuses' MAC address, the flash gives its
/// identification before the erase, the erase is whole sectors, and the rest of the last sector reads
/// as erased while the sector after it is untouched.
#[test]
fn the_jtag_route_erases_programs_reads_back_and_then_starts_the_chip() {
    let image = pattern(5000);
    let mut route = jtag(Chip::new(), Some(ITS_MAC));
    let report = jtag_write(&mut route, &image).unwrap();
    assert_eq!(
        (report.identity.value, report.identity.what, report.base, report.bytes),
        (ITS_MAC.value(), JTAG_MAC_SETTLES, 0, 5000)
    );
    assert_eq!(report.verification, Verification::ReadBack);
    let chip = &route.target;
    assert_eq!(chip.calls, ["mac", "identification", "erase 0x0 0x2000", "program 0x0 5000", "read 0x0 5000", "run"]);
    assert_eq!(&chip.flash[..5000], &image[..]);
    assert!(chip.flash[5000..0x2000].iter().all(|&byte| byte == 0xFF), "the rest of the last sector is erased");
    assert!(chip.flash[0x2000..].iter().all(|&byte| byte == 0xA5), "a sector past the image is untouched");
    let mut whole = jtag(Chip::new(), None);
    jtag_write(&mut whole, &pattern(FLASH as usize)).expect("an image the size of the board's flash fits it");
}

/// **A CHIP WHOSE eFUSES HOLD ANOTHER MAC ADDRESS IS REFUSED BEFORE ANYTHING IS ERASED**, and so is
/// one whose eFuses cannot be read.
#[test]
fn a_chip_reading_another_mac_over_jtag_is_refused_before_anything_is_erased() {
    let mut route = jtag(Chip::new(), Some(ANOTHER_MAC));
    let refused = jtag_write(&mut route, &pattern(100)).unwrap_err().to_string();
    assert!(refused.contains("it is another chip") && refused.ends_with("Nothing was erased."), "{refused}");
    assert_eq!(route.target.calls, ["mac"]);
    let mut unread = jtag(Chip { fail: Some("mac"), ..Chip::new() }, Some(ITS_MAC));
    let refused = jtag_write(&mut unread, &pattern(100)).unwrap_err().to_string();
    assert!(refused.contains("reading the chip's MAC address") && refused.ends_with("Nothing was erased."), "{refused}");
    assert_eq!(unread.target.calls, ["mac"]);
}

/// **A FLASH THAT GIVES NO IDENTIFICATION, AND AN IMAGE THE BOARD's FLASH CANNOT HOLD, ARE REFUSED
/// BEFORE ANYTHING IS ERASED.** A flash that is not there reads as its lines do, all ones or all
/// zeros.
#[test]
fn a_silent_flash_and_an_image_past_the_flash_are_refused_before_anything_is_erased() {
    for id in [[0xFF; 3], [0x00; 3]] {
        let mut route = jtag(Chip { id, ..Chip::new() }, None);
        let refused = jtag_write(&mut route, &pattern(100)).unwrap_err().to_string();
        assert!(refused.contains("gives no identification") && refused.ends_with("Nothing was erased."), "{refused}");
        assert_eq!(route.target.calls, ["mac", "identification"]);
    }
    let mut route = jtag(Chip::new(), None);
    let refused = jtag_write(&mut route, &pattern(FLASH as usize + 1)).unwrap_err().to_string();
    assert!(refused.contains("this board's flash holds 65536 bytes") && refused.ends_with("Nothing was erased."), "{refused}");
    assert_eq!(route.target.calls, ["mac"]);
}

/// **A FAILED STEP STOPS THE WRITE, AND THE CHIP IS NOT STARTED AFTER IT**: a program that fails is
/// reported with nothing after it, and a byte that reads back otherwise is the verification's failure,
/// named by its address.
#[test]
fn a_failed_program_or_a_differing_read_back_stops_the_write_before_the_chip_starts() {
    let mut route = jtag(Chip { fail: Some("program"), ..Chip::new() }, None);
    let refused = jtag_write(&mut route, &pattern(100)).unwrap_err().to_string();
    assert!(refused.contains("programming the flash from 0x0") && refused.contains("the program failed"), "{refused}");
    assert!(refused.ends_with(HALF_WRITTEN), "{refused}");
    assert_eq!(route.target.calls, ["mac", "identification", "erase 0x0 0x1000", "program 0x0 100"]);
    let mut stuck = jtag(Chip { stuck: Some(10), ..Chip::new() }, None);
    let differs = jtag_write(&mut stuck, &pattern(100)).unwrap_err();
    assert!(matches!(differs, FlashError::Verify { address: 10, .. }), "{differs:?}");
    assert!(!stuck.target.calls.iter().any(|call| call == "run"), "{:?}", stuck.target.calls);
}

/// What a write over JTAG came to: its report or its refusal, the chip after it, and what a person was told.
struct OverJtag {
    report: Result<Report, String>,
    chip: Chip,
    told: Vec<String>,
}

/// Writes `image` over JTAG to a board of `chip` that holds `flash`, as `lamella flash` does, its record giving the offset
/// `stated`.
fn over_jtag(chip: &'static EspChip, flash: Vec<u8>, image: &[u8], stated: Option<u32>) -> OverJtag {
    let size = flash.len() as u32;
    let mut route = EspJtag::new(Chip { flash, ..Chip::new() }, chip, chip.boot.unwrap(), size, Some(ITS_MAC));
    let mut told = Vec::new();
    let revision = ((chip.revisions.first / 100) as u8, (chip.revisions.first % 100) as u8);
    let report = route.write(image, stated, revision, &Allow::Any, &mut |line| told.push(line.to_owned()));
    OverJtag { report: report.map_err(|why| why.to_string()), chip: route.target, told }
}

/// **OVER JTAG AN ESP-IDF APPLICATION GOES INTO THE PARTITION THAT THE BOARD's BOOTLOADER STARTS TOO**, on each chip that has the route, and
/// everything else in the flash stays; an image that the ROM starts goes to the offset the ROM boots from, and says what it replaces.
#[test]
fn over_jtag_an_application_goes_into_the_partition_that_the_bootloader_starts() {
    for chip in [&ESP32_C6, &ESP32_S31] {
        let before = shipped(chip);
        let program = application(chip, "blink", "7", 0x2_3000);
        let written = over_jtag(chip, before.clone(), &program, None);
        let report = written.report.unwrap();
        assert_eq!((report.base, report.bytes, report.verification), (0x1_0000, program.len(), Verification::ReadBack));
        let end = (0x1_0000 + program.len()).next_multiple_of(0x1000);
        let after = &written.chip.flash;
        assert!(after[0x1_0000..0x1_0000 + program.len()] == program, "{}", chip.name);
        assert!(after[..0x1_0000] == before[..0x1_0000] && after[end..] == before[end..], "{}: the rest stays", chip.name);
        assert!(written.told[0].contains("The program goes into the partition \"factory\""), "{:?}", written.told);
        let sectors = end - 0x1_0000;
        assert_eq!(
            written.chip.calls,
            [
                String::from("mac"),
                String::from("read 0x0 135168"),
                String::from("identification"),
                format!("erase 0x10000 {sectors:#x}"),
                format!("program 0x10000 {}", program.len()),
                format!("read 0x10000 {}", program.len()),
                String::from("run")
            ]
        );
        let image = for_the_rom(chip, 0x3000);
        let written = over_jtag(chip, before, &image, None);
        assert_eq!(written.report.unwrap().base, chip.boot.unwrap().flash_offset, "{}", chip.name);
        assert!(written.told[0].contains("This replaces the bootloader of ESP-IDF v5.5.2"), "{:?}", written.told);
    }
}

/// **A BOARD THAT A WRITE OVER JTAG REFUSES GOES ON AS IT WAS**: looking at its flash halted the chip, so it is started again, unless something
/// in its flash was touched.
#[test]
fn a_board_that_a_write_over_jtag_refuses_goes_on_as_it_was() {
    let chip = &ESP32_C6;
    let program = application(chip, "blink", "7", 0x5000);
    let bare = erased(1 << 20);
    let refused = over_jtag(chip, bare.clone(), &program, None);
    let why = refused.report.unwrap_err();
    assert!(why.contains("has no bootloader at 0x0") && why.ends_with("Nothing was erased."), "{why}");
    assert!(refused.chip.flash == bare);
    assert_eq!(refused.chip.calls, ["mac", "read 0x0 135168", "run"]);

    let refused = over_jtag(chip, shipped(chip), &program, Some(0x2_0000));
    assert!(refused.report.unwrap_err().contains("belongs at 0x20000"));
    assert_eq!(refused.chip.calls.last().map(String::as_str), Some("run"));

    let boot = chip.boot.unwrap();
    let silent = Chip { id: [0xFF; 3], flash: shipped(chip), ..Chip::new() };
    let mut route = EspJtag::new(silent, chip, boot, 4 << 20, None);
    let why = route.write(&program, None, (0, 1), &Allow::Any, &mut |_| {}).unwrap_err().to_string();
    assert!(why.contains("gives no identification"), "{why}");
    assert_eq!(route.target.calls.last().map(String::as_str), Some("run"));

    let failing = Chip { fail: Some("program"), flash: shipped(chip), ..Chip::new() };
    let mut route = EspJtag::new(failing, chip, boot, 4 << 20, None);
    assert!(route.write(&program, None, (0, 1), &Allow::Any, &mut |_| {}).is_err());
    assert!(!route.target.calls.contains(&String::from("run")), "half written: {:?}", route.target.calls);

    let mut route = EspJtag::new(Chip { flash: shipped(chip), ..Chip::new() }, chip, boot, 4 << 20, None);
    let refused = route.write(&program, None, (0, 1), &Allow::Identities(vec![1]), &mut |_| {});
    assert!(matches!(refused, Err(FlashError::NotAllowed { .. })), "{refused:?}");
    assert_eq!(route.target.calls, ["mac"], "nothing halted it, so nothing starts it");
}

/// **THE ROUTE's OWN FACTS**: the chip's own JTAG over its controller is a probe route, bound to its
/// board as a soldered debugger is, writing at the offset the ROM boots from by 4 KiB sectors.
#[test]
fn the_jtag_route_is_a_probe_route_bound_to_its_board() {
    let route = crate::programmer_for("espressif-esp32-c6-devkitc-1").expect("the C6 is routed").programmer;
    assert!(route.writes_over_a_probe());
    assert_eq!(route.usb_identity(), Some((0x303A, 0x1001)));
    assert_eq!(route.esp_chip().map(|chip| chip.name), Some("ESP32-C6"));
    assert_eq!(route.flash_base(), Ok(0));
    assert_eq!(route.units(5000), "2 sectors");
    assert_eq!(route.description(), jtag(Chip::new(), None).mechanism());
}

/// The ESP32-S31's row with those of the route groups `flash`, `boot` and `rom_serial` asked for
/// filled from the ESP32-C6's: a chip the table names, whose row lacks the others.
fn s31_with(flash: bool, boot: bool, rom_serial: bool) -> EspChip {
    EspChip {
        flash: ESP32_C6.flash.filter(|_| flash),
        boot: ESP32_C6.boot.filter(|_| boot),
        rom_serial: ESP32_C6.rom_serial.filter(|_| rom_serial),
        ..ESP32_S31
    }
}

/// **THE JTAG ROUTE NEEDS WHERE THE ROM BOOTS AN IMAGE FROM AND WHAT REACHES THE FLASH**, and a chip
/// whose row lacks either is refused naming every fact it lacks, in a reader's words: the chip, what
/// cannot be done, and the facts, never the table's own names for its groups. The ESP32-S31's own row
/// gives both, so the route takes its facts; without its boot group, the route names that alone.
#[test]
fn the_jtag_route_refuses_a_chip_naming_every_fact_its_row_lacks() {
    assert_eq!(jtag_route_facts(&ESP32_C6), Ok((ESP32_C6.boot.unwrap(), ESP32_C6.flash.unwrap())));
    assert_eq!(jtag_route_facts(&ESP32_S31), Ok((ESP32_S31_BOOT, ESP32_S31_JTAG_FLASH)));
    assert_eq!(
        jtag_route_facts(&s31_with(false, false, false)).unwrap_err(),
        "the chip table does not say where the ESP32-S31's ROM boots an image from, and gives the ESP32-S31 no flash pins or routine RAM, so lamella flash cannot write it over JTAG"
    );
    assert_eq!(
        jtag_route_facts(&EspChip { boot: None, ..ESP32_S31 }).unwrap_err(),
        "the chip table does not say where the ESP32-S31's ROM boots an image from, so lamella flash cannot write it over JTAG"
    );
    assert_eq!(
        jtag_route_facts(&s31_with(true, false, false)).unwrap_err(),
        "the chip table does not say where the ESP32-S31's ROM boots an image from, so lamella flash cannot write it over JTAG"
    );
    assert_eq!(
        jtag_route_facts(&s31_with(false, true, false)).unwrap_err(),
        "the chip table gives the ESP32-S31 no flash pins or routine RAM, so lamella flash cannot write it over JTAG"
    );
    assert!(jtag_route_facts(&s31_with(true, true, false)).is_ok(), "the serial dialect is not this route's");
}

/// **THE ROUTE THROUGH THE ROM NEEDS WHERE THE ROM BOOTS AN IMAGE FROM AND HOW IT SPEAKS THE SERIAL
/// PROTOCOL**, and a chip whose row lacks either is refused naming every fact it lacks. The
/// ESP32-S31's own row gives both, so the route takes its facts; without its serial group, the route
/// names the serial protocol alone, and without its boot group as well, both.
#[test]
fn the_serial_route_refuses_a_chip_naming_every_fact_its_row_lacks() {
    assert_eq!(serial_route_facts(&ESP32_C6), Ok((ESP32_C6.boot.unwrap(), ESP32_C6.rom_serial.unwrap())));
    assert_eq!(
        serial_route_facts(&ESP32_S31),
        Ok((ESP32_S31_BOOT, RomSerial { status_bytes: 4, flash_begin_takes_fifth_word: true, flash_supply: None }))
    );
    assert_eq!(
        serial_route_facts(&EspChip { rom_serial: None, ..ESP32_S31 }).unwrap_err(),
        "the chip table does not say how the ESP32-S31's ROM speaks the serial download protocol, so lamella flash cannot write it through its ROM"
    );
    assert_eq!(
        serial_route_facts(&EspChip { boot: None, rom_serial: None, ..ESP32_S31 }).unwrap_err(),
        "the chip table does not say where the ESP32-S31's ROM boots an image from or how it speaks the serial download protocol, so lamella flash cannot write it through its ROM"
    );
    assert_eq!(
        serial_route_facts(&s31_with(false, false, true)).unwrap_err(),
        "the chip table does not say where the ESP32-S31's ROM boots an image from, so lamella flash cannot write it through its ROM"
    );
    assert_eq!(
        serial_route_facts(&s31_with(false, true, false)).unwrap_err(),
        "the chip table does not say how the ESP32-S31's ROM speaks the serial download protocol, so lamella flash cannot write it through its ROM"
    );
    assert!(serial_route_facts(&s31_with(false, true, true)).is_ok(), "the flash pins are not this route's");
}
