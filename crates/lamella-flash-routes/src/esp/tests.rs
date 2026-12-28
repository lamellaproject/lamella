use super::*;
use lamella_esp_chip::{ESP32_P4, ESP32_S31, ESP32_S31_BOOT, ESP32_S31_JTAG_FLASH};
use lamella_esp_serial::{Command, md5_hex};
use lamella_flash_backend::{flash, Allow, Verification, VerifyPolicy};
use lamella_serial_port::UsbIdentity;

/// The MAC address [`Rom`]'s eFuses hold.
const ITS_MAC: Mac = Mac([0x9C, 0xCC, 0x01, 0x43, 0xDD, 0xC8]);
/// Another chip's MAC address.
const ANOTHER_MAC: Mac = Mac([0x9C, 0xCC, 0x01, 0x00, 0x00, 0x01]);

const SYNC: u8 = Command::Sync as u8;
const READ_REG: u8 = Command::ReadReg as u8;
const BEGIN: u8 = Command::FlashDeflBegin as u8;
const DIGEST: u8 = Command::SpiFlashMd5 as u8;

/// An ESP32-C6's ROM in download mode, as far as a write needs one. It answers SYNC eight times, as
/// the C6's ROM does; a register read with the word its eFuses hold, which name [`ITS_MAC`] and
/// revision v0.2; the digest request with `digest`; and every other request with success. It keeps
/// each request's opcode and argument words, and counts the control-line writes after the write's
/// last command.
struct Rom {
    digest: Vec<u8>,
    pending: Vec<u8>,
    requests: Vec<(u8, Vec<u32>)>,
    /// Answers nothing: a chip that is not in download mode.
    silent: bool,
    /// Fails each control-line write after the write's last command: a port that goes away with the
    /// reset that starts the image.
    gone_after_end: bool,
    signals_after_end: usize,
    /// How many status bytes end each answer: four, as the ESP32-C6's ROM sends, or two.
    status_bytes: usize,
    /// The chip the ROM is in, whose identity eFuses a register read reaches: the ESP32-C6, or another.
    chip: &'static EspChip,
    /// The word its revision is read from: v0.2 on the ESP32-C6.
    revision_word: u32,
}

impl Rom {
    /// A ROM whose flash holds `image` once it is written.
    fn holding(image: &[u8]) -> Rom {
        Rom {
            digest: md5_hex(image),
            pending: Vec::new(),
            requests: Vec::new(),
            silent: false,
            gone_after_end: false,
            signals_after_end: 0,
            status_bytes: 4,
            chip: &ESP32_C6,
            revision_word: 2 << 18,
        }
    }

    fn opcodes(&self) -> Vec<u8> {
        self.requests.iter().map(|(command, _)| *command).collect()
    }

    /// The argument words of the request `command`, which must have been made once.
    fn request(&self, command: u8) -> &[u32] {
        let made: Vec<&(u8, Vec<u32>)> = self.requests.iter().filter(|(made, _)| *made == command).collect();
        assert_eq!(made.len(), 1, "{command:#04x} was asked once");
        &made[0].1
    }

    /// Whether the write's last command has come: the digest request, which no end command follows.
    fn ended(&self) -> bool {
        self.opcodes().contains(&DIGEST)
    }

    fn signal(&mut self) -> Result<(), PortError> {
        if !self.ended() {
            return Ok(());
        }
        self.signals_after_end += 1;
        if self.gone_after_end {
            return Err(PortError::Signal { what: "RTS on", code: 22 });
        }
        Ok(())
    }
}

impl Port for Rom {
    fn write(&mut self, bytes: &[u8]) -> Result<(), PortError> {
        if self.silent {
            return Ok(());
        }
        let body = lamella_esp_serial::unescape(&bytes[1..bytes.len() - 1]);
        let command = body[1];
        let words: Vec<u32> =
            body[8..].chunks_exact(4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect();
        let chip = self.chip;
        let efuses = [(chip.mac_low, 0x0143_DDC8), (chip.mac_high, 0x0000_9CCC), (chip.revision.register, self.revision_word)];
        let value: u32 = match command {
            READ_REG => efuses.iter().find(|(address, _)| words.first() == Some(address)).map_or(0, |(_, word)| *word),
            _ => 0,
        };
        let data: &[u8] = if command == DIGEST { &self.digest } else { &[] };
        let mut packet = vec![0x01, command];
        packet.extend_from_slice(&u16::try_from(data.len() + self.status_bytes).unwrap().to_le_bytes());
        packet.extend_from_slice(&value.to_le_bytes());
        packet.extend_from_slice(data);
        packet.resize(packet.len() + self.status_bytes, 0);
        for _ in 0..if command == SYNC { 8 } else { 1 } {
            self.pending.extend_from_slice(&lamella_esp_serial::frame(&packet));
        }
        self.requests.push((command, words));
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], _timeout_ms: u32) -> Result<usize, PortError> {
        let take = self.pending.len().min(buffer.len());
        buffer[..take].copy_from_slice(&self.pending[..take]);
        self.pending.drain(..take);
        Ok(take)
    }

    fn set_dtr(&mut self, _on: bool) -> Result<(), PortError> {
        self.signal()
    }

    fn set_rts(&mut self, _on: bool) -> Result<(), PortError> {
        self.signal()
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

/// The route to the C6 behind `rom`, its 8 MB flash described, chosen as `named`.
fn route(rom: Rom, named: Option<Mac>) -> EspRomSerial<Rom> {
    EspRomSerial::new(rom, &ESP32_C6, serial_route_facts(&ESP32_C6).unwrap(), Connector::ChipUsbSerial, FlashParams::serial_nor(8 << 20), named)
}

/// `route` writes `image` at `base`.
fn write(route: &mut EspRomSerial<Rom>, image: &[u8], base: u32) -> Result<lamella_flash_backend::Report, FlashError> {
    flash(route, &Image { bytes: image, base }, VerifyPolicy::ReadBack, &Allow::Any)
}

/// **THE ROM NAMES THE CHIP BY THE MAC ADDRESS ITS eFUSES HOLD, AND NOTHING IS WRITTEN TO ASK IT**:
/// the identity is that address, and the requests are the sync and the three register reads.
#[test]
fn the_rom_names_the_chip_by_its_mac_and_nothing_is_written_to_ask_it() {
    let mut route = route(Rom::holding(&[]), Some(ITS_MAC));
    let identity = route.identify().unwrap();
    assert_eq!((identity.value, identity.what), (0x9CCC_0143_DDC8, MAC_SETTLES));
    assert_eq!(route.into_port().opcodes(), [SYNC, READ_REG, READ_REG, READ_REG]);
}

/// **A CHIP READING ANOTHER MAC THAN THE ONE ITS PORT WAS CHOSEN BY IS REFUSED BEFORE ANYTHING IS
/// ERASED**: no write is declared, and the refusal names both addresses.
#[test]
fn a_chip_reading_another_mac_is_refused_before_anything_is_erased() {
    let image = [0x6F, 0, 0, 0];
    let mut route = route(Rom::holding(&image), Some(ANOTHER_MAC));
    let refused = write(&mut route, &image, 0).unwrap_err().to_string();
    for part in ["9C:CC:01:43:DD:C8", "9C:CC:01:00:00:01", "Nothing was erased."] {
        assert!(refused.contains(part), "{part}: {refused}");
    }
    assert!(!route.into_port().opcodes().contains(&BEGIN));
}

/// **A CHIP OF A REVISION THE CHIP TABLE DOES NOT DESCRIBE IS REFUSED BEFORE ANYTHING IS ERASED**: an
/// ESP32-P4 of revision v1.3, which keeps its memory in another order than the row says, so that software
/// made for the row's revisions does not start on it. The refusal names the chip's revision and the ones
/// described. The same write to a chip of revision v3.2 is made, at flash offset `0x2000`.
#[test]
fn a_chip_of_a_revision_the_table_does_not_describe_is_refused_before_anything_is_erased() {
    let image = [0x6F, 0, 0, 0];
    let route_to = |revision_word: u32| {
        let rom = Rom { chip: &ESP32_P4, revision_word, ..Rom::holding(&image) };
        let facts = serial_route_facts(&ESP32_P4).unwrap();
        EspRomSerial::new(rom, &ESP32_P4, facts, Connector::ChipUsbSerial, FlashParams::serial_nor(16 << 20), Some(ITS_MAC))
    };
    let mut older = route_to(0x13);
    let refused = write(&mut older, &image, 0x2000).unwrap_err().to_string();
    for part in ["ESP32-P4", "v1.3", "v3.0 to v3.99", "Nothing was erased."] {
        assert!(refused.contains(part), "{part}: {refused}");
    }
    assert!(!older.into_port().opcodes().contains(&BEGIN), "no write is declared");
    let mut described = route_to(0x32);
    write(&mut described, &image, 0x2000).unwrap();
    assert_eq!(described.into_port().request(BEGIN)[3], 0x2000);
}

/// **AN IMAGE IS WRITTEN COMPRESSED AT ITS FLASH OFFSET AND CHECKED BY THE ROM's DIGEST, AND THE
/// REPORT SAYS SO**: the chip is identified first; the compressed write declares the image's length
/// to a whole sector at offset 0; the digest is asked over exactly the image; the chip is reset into
/// the image; and the report's verification is what the route got instead of a read-back.
#[test]
fn an_image_is_written_compressed_at_its_offset_and_checked_by_the_roms_digest() {
    let image: Vec<u8> = (0..5000u32).map(|n| (n * 7 % 251) as u8).collect();
    let mut route = route(Rom::holding(&image), Some(ITS_MAC));
    let report = write(&mut route, &image, 0).unwrap();
    assert_eq!((report.identity.value, report.base, report.bytes), (ITS_MAC.value(), 0, 5000));
    assert_eq!(report.verification, Verification::NotPossible(route.mechanism()));
    let rom = route.into_port();
    assert_eq!(rom.opcodes()[..4], [SYNC, READ_REG, READ_REG, READ_REG], "identified before the write");
    let begin = rom.request(BEGIN);
    assert_eq!((begin[0], begin[3]), (8192, 0), "the image's length to a whole sector, at offset 0");
    assert_eq!(rom.request(DIGEST)[..2], [0, 5000], "the digest is asked over the image");
    assert!(rom.signals_after_end >= 3, "the chip is reset into the image");
}

/// **THE ROUTE KEEPS HOW LONG THE ROM TOOK TO ANSWER THE WRITE's DECLARATION**, so the write can say
/// it; before a write there is no such time.
#[test]
fn the_route_keeps_how_long_the_rom_took_to_answer_the_writes_declaration() {
    let image: Vec<u8> = (0..5000u32).map(|n| (n * 11 % 251) as u8).collect();
    let mut route = route(Rom::holding(&image), Some(ITS_MAC));
    assert_eq!(route.declaration_answered_in(), None, "no write yet");
    write(&mut route, &image, 0).unwrap();
    assert!(route.declaration_answered_in().is_some(), "the declaration's answer was timed");
}

/// **THE ROUTE SPEAKS THE DIALECT ITS FACTS GIVE, NOT THE ESP32-C6's**: given a ROM that ends each
/// answer with two status bytes and declares a flash write in four argument words, it names the chip
/// and writes the image in that dialect, its declaration in four words.
#[test]
fn the_route_speaks_the_dialect_its_facts_give_not_the_c6s() {
    let image: Vec<u8> = (0..3000u32).map(|n| (n * 13 % 251) as u8).collect();
    let mut rom = Rom::holding(&image);
    rom.status_bytes = 2;
    let two_bytes = RomSerial { status_bytes: 2, flash_begin_takes_fifth_word: false };
    let facts = (ESP32_C6.boot.unwrap(), two_bytes);
    let mut route = EspRomSerial::new(rom, &ESP32_C6, facts, Connector::ChipUsbSerial, FlashParams::serial_nor(8 << 20), Some(ITS_MAC));
    let report = write(&mut route, &image, 0).unwrap();
    assert_eq!((report.identity.value, report.bytes), (ITS_MAC.value(), 3000));
    let rom = route.into_port();
    assert_eq!(rom.opcodes()[..4], [SYNC, READ_REG, READ_REG, READ_REG], "identified before the write");
    assert_eq!(rom.request(BEGIN).len(), 4, "the declaration in four argument words");
}

/// **A DIGEST THAT DOES NOT MATCH FAILS THE WRITE, NAMING BOTH**; the write's declaration has
/// erased, so the refusal does not say that nothing was.
#[test]
fn a_digest_that_does_not_match_fails_the_write() {
    let image = vec![0x11; 300];
    let mut rom = Rom::holding(&image);
    rom.digest = md5_hex(b"what the flash holds");
    let failed = write(&mut route(rom, None), &image, 0).unwrap_err().to_string();
    for digest in [md5_hex(&image), md5_hex(b"what the flash holds")] {
        assert!(failed.contains(core::str::from_utf8(&digest).unwrap()), "{failed}");
    }
    assert!(!failed.contains("Nothing was erased"), "{failed}");
}

/// **A CHIP THAT DOES NOT ANSWER IS NOT IN DOWNLOAD MODE, AND NOTHING WAS ERASED.**
#[test]
fn a_chip_that_does_not_answer_is_reported_with_nothing_erased() {
    let mut rom = Rom::holding(&[]);
    rom.silent = true;
    let refused = write(&mut route(rom, Some(ITS_MAC)), &[1, 2, 3, 4], 0).unwrap_err().to_string();
    assert!(refused.contains("download mode") && refused.contains("Nothing was erased."), "{refused}");
}

/// **A PORT THAT FAILS DURING THE RESET THAT STARTS THE IMAGE STILL REPORTS THE WRITE AS VERIFIED**,
/// and says what to do if the program does not run.
#[test]
fn a_port_failing_in_the_closing_reset_reports_the_verified_write() {
    let image = vec![0x22; 64];
    let mut rom = Rom::holding(&image);
    rom.gone_after_end = true;
    let failed = write(&mut route(rom, Some(ITS_MAC)), &image, 0).unwrap_err().to_string();
    for part in ["was written", "MD5", "matched", "RESET"] {
        assert!(failed.contains(part), "{part}: {failed}");
    }
}

/// **AN IMAGE FOR ANOTHER FLASH OFFSET IS REFUSED BEFORE THE CHIP IS ASKED ANYTHING**: the route
/// writes from the offset the chip's ROM boots from.
#[test]
fn an_image_for_another_offset_is_refused_before_the_chip_is_asked() {
    let mut route = route(Rom::holding(&[]), Some(ITS_MAC));
    let refused = write(&mut route, &[0; 4], 0x1_0000);
    assert!(matches!(refused, Err(FlashError::WrongBase { stated: 0x1_0000, expected: 0 })), "{refused:?}");
    assert!(route.into_port().requests.is_empty());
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
    EspJtag::new(chip, ESP32_C6.boot.unwrap(), FLASH, named)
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
    assert_eq!(route.target.calls, ["mac", "identification", "erase 0x0 0x1000", "program 0x0 100"]);
    let mut stuck = jtag(Chip { stuck: Some(10), ..Chip::new() }, None);
    let differs = jtag_write(&mut stuck, &pattern(100)).unwrap_err();
    assert!(matches!(differs, FlashError::Verify { address: 10, .. }), "{differs:?}");
    assert!(!stuck.target.calls.iter().any(|call| call == "run"), "{:?}", stuck.target.calls);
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
        Ok((ESP32_S31_BOOT, RomSerial { status_bytes: 4, flash_begin_takes_fifth_word: true }))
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
