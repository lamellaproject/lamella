//! Jobs that share one visit of the loader, and the ones that read: driven against the model of a chip's ROM.

use super::*;
use crate::model::{Event, Rom};
use lamella_esp_chip::{ESP32_C6, ESP32_P4, ESP32_P4_FLASH_SUPPLY, ESP32_S31};

const MAC: [u8; 6] = [0x00, 0x00, 0x5E, 0x00, 0x53, 0x04];
const FLASH: u32 = 0x4_0000;
const PARAMS: FlashParams = FlashParams::serial_nor(FLASH);
const PORT: Connector = Connector::ChipUsbSerial;

/// An ESP32-P4 of revision v3.2 whose flash holds a different byte at each of its places.
fn chip() -> Rom {
    of(&ESP32_P4, 2)
}

/// `chip` of the revision that has the minor number `minor`, with the same flash.
fn of(chip: &EspChip, minor: u8) -> Rom {
    Rom::new(chip, MAC, ((chip.revisions.first / 100) as u8, minor), (0..FLASH).map(|n| (n * 31 / 7) as u8).collect())
}

/// Each job that uses the flash of `chip`.
fn jobs(chip: &EspChip) -> [Session; 3] {
    let dialect = Dialect::of(chip).unwrap();
    [
        Session::read_flash(PORT, dialect, PARAMS, 0x8000, 0xC00),
        Session::digest_of(PORT, dialect, PARAMS, 0, 0x2_0000),
        Session::write_flash_compressed(PORT, dialect, PARAMS, 0x1_0000, alloc::vec![7; 9000], deflate::Method::Fixed),
    ]
}

fn dialect() -> Dialect {
    Dialect::of(&ESP32_P4).unwrap()
}

/// Drives `session` to its end against `rom`, as a host does.
fn drive(session: &mut Session, rom: &mut Rom) -> Step {
    drive_reading(100, session, rom)
}

/// Drives `session` to its end against `rom`, as a host does that gets at most `most` bytes with one read.
fn drive_reading(most: usize, session: &mut Session, rom: &mut Rom) -> Step {
    let mut buffer = alloc::vec![0; most];
    for _ in 0..1_000_000 {
        match session.poll() {
            Step::Do(Action::Write(bytes)) => rom.receive(&bytes),
            Step::Do(Action::SetDtr(on)) => rom.set_dtr(on),
            Step::Do(Action::SetRts(on)) => rom.set_rts(on),
            Step::Do(Action::Delay(_) | Action::Reopen { .. }) => {}
            Step::Await { .. } => match rom.send(&mut buffer) {
                0 => session.timeout(),
                got => session.feed(&buffer[..got]),
            },
            done => return done,
        }
    }
    panic!("the session did not end");
}

/// **A CHIP OTHER THAN THE ONE NAMED IS REFUSED BY ITS ROM's OWN ANSWER, BEFORE A REGISTER IS READ**: the eFuses of the chip
/// named are not where the other chip has any, and a ROM asked for such an address stops. The refusal names both chips.
#[test]
fn another_chip_is_refused_by_its_roms_own_answer_before_a_register_is_read() {
    for (there, named, says) in [
        (&ESP32_C6, &ESP32_P4, "an ESP32-C6, and not an ESP32-P4"),
        (&ESP32_P4, &ESP32_S31, "an ESP32-P4, and not an ESP32-S31"),
    ] {
        let mut rom = Rom::new(there, MAC, (0, 0), Vec::new());
        let mut session = Session::identify(PORT, named, dialect());
        let Step::Failed(why) = drive(&mut session, &mut rom) else { panic!("it was taken") };
        assert!(matches!(why, Error::AnotherChip { .. }) && alloc::format!("{why}").contains(says), "{why}");
        assert_eq!(rom.opcodes(), [Command::Sync as u8, Command::GetSecurityInfo as u8]);
    }
    let mut rom = chip();
    rom.security[12] = 9;
    let Step::Failed(why) = drive(&mut Session::identify(PORT, &ESP32_P4, dialect()), &mut rom) else { panic!("taken") };
    assert!(alloc::format!("{why}").contains("does not know, number 9"), "{why}");
}

/// **A CHIP NAMES ITSELF, ITS REVISION AND ITS SECURITY FEATURES**, and one that allows only the secure download mode is
/// refused by that name, since nothing that is written to it could be checked.
#[test]
fn a_chip_names_itself_its_revision_and_its_security_features() {
    let mut rom = chip();
    rom.security[0] = 1;
    rom.security[4] = 0b111;
    let Step::Identified { mac, revision, security } = drive(&mut Session::identify(PORT, &ESP32_P4, dialect()), &mut rom)
    else {
        panic!("it named itself")
    };
    assert_eq!((mac, revision, security.chip_id), (MAC, (3, 2), 18));
    assert!(security.secure_boot() && security.flash_encryption() && !security.secure_download());
    for (count, on) in [(0, false), (0b1, true), (0b11, false), (0b111, true)] {
        assert_eq!(SecurityInfo { flash_crypt_count: count, ..security }.flash_encryption(), on, "{count:#b}");
    }
    rom.security[0] = 0b100;
    let refused = drive(&mut Session::identify(PORT, &ESP32_P4, dialect()), &mut rom);
    assert_eq!(refused, Step::Failed(Error::SecureDownloadOnly));
}

/// **ANY SPAN OF THE FLASH IS READ AS IT IS**, in requests of at most 64 bytes, and past the flash's end nothing is asked.
#[test]
fn any_span_of_the_flash_is_read_as_it_is() {
    for (offset, len) in [(0u32, 0u32), (0, 1), (5, 63), (0x8000, 64), (0x8001, 65), (0x8000, 0xC00), (FLASH - 3, 3)] {
        let mut rom = chip();
        let read = drive(&mut Session::read_flash(PORT, dialect(), PARAMS, offset, len), &mut rom);
        assert_eq!(read, Step::Read(rom.flash[offset as usize..(offset + len) as usize].to_vec()), "{offset:#x} {len}");
        let asked: Vec<Vec<u32>> = rom.arguments(Command::ReadFlash);
        assert_eq!(asked.len(), len.div_ceil(64) as usize);
        assert!(asked.iter().all(|args| args[1] <= 64));
    }
    let mut rom = chip();
    let past = drive(&mut Session::read_flash(PORT, dialect(), PARAMS, FLASH - 3, 4), &mut rom);
    assert_eq!(past, Step::Failed(Error::DoesNotFit { end: u64::from(FLASH) + 1, capacity: FLASH }));
    assert!(rom.events.is_empty(), "the chip was not even reset");
}

/// **AN ANSWER THAT THE CHIP's USB PORT KEEPS BACK IS FETCHED**: the ROM sends what it has behind every newline and ends no answer whose last
/// packet is full, so a piece of the flash with 64 bytes of its answer behind the last newline comes only with the answer to another request.
/// One such request is sent where it is needed, and what comes behind it is read right too, by the next job of the visit as well.
#[test]
fn an_answer_that_the_chips_usb_port_keeps_back_is_fetched() {
    for chip in [&ESP32_C6, &ESP32_S31, &ESP32_P4] {
        let mut rom = of(chip, 2);
        for (n, piece) in rom.flash.chunks_mut(64).take(3 * 64).enumerate() {
            piece.fill(0x55);
            piece[64 - n / 64..].fill(0xC0);
            piece[n % 64] = b'\n';
        }
        let dialect = Dialect::of(chip).unwrap();
        let len = 3 * 64 * 64;
        for (visit, most) in [100, 64, 7].into_iter().enumerate() {
            let read = drive_reading(most, &mut Session::read_flash(PORT, dialect, PARAMS, 0, len).staying(), &mut rom);
            assert_eq!(read, Step::Read(rom.flash[..len as usize].to_vec()), "{}, {most} bytes to a read", chip.name);
            let others = rom.arguments(Command::GetSecurityInfo).len();
            assert_eq!(others, 3 * (visit + 1), "{}: one more request for each piece that needs it, and for no other", chip.name);
        }
        for (offset, len) in [(4 * 64, 64), (64 * 64 + 5 * 64, 64), (0, 64)] {
            let read = drive(&mut Session::read_flash(PORT, dialect, PARAMS, offset, len).staying().from_the_loader(true), &mut rom);
            assert_eq!(read, Step::Read(rom.flash[offset as usize..][..64].to_vec()), "{}: {offset:#x}", chip.name);
        }
        let hashed = drive(&mut Session::digest_of(PORT, dialect, PARAMS, 0, 4096).from_the_loader(true), &mut rom);
        assert_eq!(hashed, Step::Hashed(crate::digest::md5(&rom.flash[..4096])), "{}", chip.name);
    }
}

/// **A DIGEST OF THE FLASH IS GIVEN AS ITS BYTES**, in both of the forms it may arrive in, and an answer that is no digest
/// stops the session.
#[test]
fn a_digest_of_the_flash_is_given_as_its_bytes() {
    let mut rom = chip();
    let hashed = drive(&mut Session::digest_of(PORT, dialect(), PARAMS, 0x1003, 0x5_00), &mut rom);
    assert_eq!(hashed, Step::Hashed(rom.digest(0x1003, 0x500)));
    let raw = crate::digest::md5(b"raw");
    assert_eq!(read_digest(&raw), Some((raw, DigestEncoding::Raw)));
    assert_eq!(read_digest(&crate::digest::md5_hex(b"raw")), Some((raw, DigestEncoding::AsciiHex)));
    for other in [&[][..], &[0; 15], &[b'g'; 32]] {
        assert_eq!(read_digest(other), None);
    }
}

/// **SEVERAL JOBS GO THROUGH ONE VISIT OF THE LOADER**: the chip is reset into it once, the flash is attached once, and the
/// chip is reset into its flash once, by the last job.
#[test]
fn several_jobs_go_through_one_visit_of_the_loader() {
    let mut rom = chip();
    let before = rom.flash.clone();
    let image: Vec<u8> = (0..9000u32).map(|n| (n % 253) as u8).collect();
    let write = |offset| Session::write_flash_compressed(PORT, dialect(), PARAMS, offset, image.clone(), deflate::Method::Fixed);
    assert!(matches!(drive(&mut Session::identify(PORT, &ESP32_P4, dialect()), &mut rom), Step::Identified { .. }));
    let table = drive(&mut Session::read_flash(PORT, dialect(), PARAMS, 0x8000, 100).staying().from_the_loader(false), &mut rom);
    assert_eq!(table, Step::Read(before[0x8000..0x8064].to_vec()));
    let hashed = drive(&mut Session::digest_of(PORT, dialect(), PARAMS, 0, 4096).staying().from_the_loader(true), &mut rom);
    assert_eq!(hashed, Step::Hashed(crate::digest::md5(&before[..4096])));
    assert!(matches!(drive(&mut write(0x1_0000).staying().from_the_loader(true), &mut rom), Step::Done { .. }));
    assert!(!rom.runs(), "the chip is still in its loader");
    assert!(matches!(drive(&mut write(0x2_0000).from_the_loader(true), &mut rom), Step::Done { .. }));
    assert!(rom.runs(), "the last job starts the chip");
    for offset in [0x1_0000, 0x2_0000] {
        assert_eq!(rom.flash[offset..offset + image.len()], image);
    }
    let resets: Vec<&Event> = rom.events.iter().filter(|event| matches!(event, Event::Reset(_))).collect();
    assert_eq!(resets, [&Event::Reset(ResetInto::DownloadMode), &Event::Reset(ResetInto::Flash)]);
    let count = |command: Command| rom.opcodes().iter().filter(|opcode| **opcode == command as u8).count();
    assert_eq!((count(Command::Sync), count(Command::SpiAttach), count(Command::SpiSetParams)), (1, 1, 1));
    assert_eq!(count(Command::WriteReg), 2, "the watchdogs are stopped once, and the supply is switched on once");
    assert_eq!(count(Command::SpiFlashMd5), 3 + 1 + 2, "the flash is seen to be read once; then the digest, and one for each write");
}

/// **AN ANSWER THAT COMES TWICE IS TAKEN ONCE**: its second copy is there before the next request was sent, so it is not the answer to that one. Taken
/// for it, the digest of the flash's first block would stand for the digest of another, and a block that differs would count as held.
#[test]
fn an_answer_that_comes_twice_is_taken_once() {
    for (chip, digests_alone) in [(&ESP32_C6, true), (&ESP32_S31, true), (&ESP32_P4, true), (&ESP32_P4, false)] {
        let mut rom = of(chip, 2);
        rom.flash = [alloc::vec![0xFF; 0x1_0000], alloc::vec![0xA5; 0x1_0000]].concat();
        let params = FlashParams::serial_nor(0x2_0000);
        let mut session = Session::digest_of(PORT, Dialect::of(chip).unwrap(), params, 0x1_0000, 0x1_0000);
        let mut buffer = [0; 4096];
        let end = loop {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => rom.receive(&bytes),
                Step::Do(Action::SetDtr(on)) => rom.set_dtr(on),
                Step::Do(Action::SetRts(on)) => rom.set_rts(on),
                Step::Do(_) => {}
                Step::Await { .. } => {
                    let twice = !digests_alone || session.outstanding() == Some(Command::SpiFlashMd5);
                    let got = rom.send(&mut buffer);
                    session.feed(&buffer[..got].repeat(if twice { 2 } else { 1 }));
                }
                done => break done,
            }
        };
        assert_eq!(end, Step::Hashed(crate::digest::md5(&[0xA5; 0x1_0000])), "{}", chip.name);
    }
}

/// **A COMPRESSED PACKET IS WAITED FOR AS LONG AS WHAT IT INFLATES TO NEEDS**: the ROM erases and writes those bytes before it answers, and one packet can
/// hold a long run of equal ones. A packet that brings little has the usual wait.
#[test]
fn a_packet_is_waited_for_as_long_as_what_it_inflates_to_needs() {
    let mut state = 1_u32;
    let mut noise = || {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (state >> 16) as u8
    };
    let mut image = alloc::vec![0; 0x18_0000];
    image.extend((0..0x2_0000).map(|_| noise()));
    let mut rom = Rom::new(&ESP32_C6, MAC, (0, 2), alloc::vec![0xFF; 4 << 20]);
    let params = FlashParams::serial_nor(4 << 20);
    let dialect = Dialect::of(&ESP32_C6).unwrap();
    let mut session = Session::write_flash_compressed(PORT, dialect, params, 0, image, deflate::Method::Fixed);
    let mut buffer = [0; 200];
    let (mut packets, mut before) = (Vec::new(), 0);
    let end = loop {
        match session.poll() {
            Step::Do(Action::Write(bytes)) => rom.receive(&bytes),
            Step::Do(Action::SetDtr(on)) => rom.set_dtr(on),
            Step::Do(Action::SetRts(on)) => rom.set_rts(on),
            Step::Do(_) => {}
            Step::Await { timeout_ms } => {
                if session.outstanding() == Some(Command::FlashDeflData) {
                    let written = rom.events.iter().map(|event| if let Event::Written { len, .. } = event { *len } else { 0 }).sum::<u32>();
                    packets.push((written - before, timeout_ms));
                    before = written;
                }
                let got = rom.send(&mut buffer);
                session.feed(&buffer[..got]);
            }
            done => break done,
        }
    };
    assert!(matches!(end, Step::Done { .. }), "{end:?}");
    for (written, wait) in &packets {
        assert!(*wait >= 3_000.max(written.saturating_sub(0x8000) / 1000 * 40), "{packets:?}");
    }
    assert!(packets[0].0 > 0x8_0000 && (20_000..30_000).contains(&packets[0].1), "{:?}", packets[0]);
    assert_eq!(packets.last().unwrap().1, 3_000, "noise does not compress");
}

/// **A WATCHDOG THAT A PROGRAM LEFT RUNNING DOES NOT END A VISIT**, on each chip and for each job that uses the flash: it is stopped
/// before the flash is touched.
#[test]
fn a_watchdog_that_a_program_left_running_does_not_end_a_visit() {
    for chip in [&ESP32_C6, &ESP32_S31, &ESP32_P4] {
        for mut session in jobs(chip) {
            let mut rom = of(chip, 2);
            rom.leave_the_watchdog_running(4);
            let end = drive(&mut session, &mut rom);
            assert!(!matches!(end, Step::Failed(_)), "{}: {end:?}", chip.name);
            assert_eq!(rom.word(chip.watchdogs.rtc), Some(0), "{}: stopped", chip.name);
            assert_eq!(rom.events.iter().filter(|event| matches!(event, Event::Reset(_))).count(), 2, "{}: our two resets", chip.name);
        }
    }
}

/// **A FLASH THAT THE ROM DOES NOT READ IS REFUSED BEFORE ANYTHING IT SAYS IS BELIEVED, AND BEFORE ANYTHING IS ERASED**, on each chip and for each
/// job that uses the flash: three digests of the same bytes are not the same.
#[test]
fn a_flash_that_the_rom_does_not_read_is_refused_before_anything_is_erased() {
    for chip in [&ESP32_C6, &ESP32_S31, &ESP32_P4] {
        for mut session in jobs(chip) {
            let mut rom = of(chip, 2);
            rom.flash_is_dead = true;
            assert_eq!(drive(&mut session, &mut rom), Step::Failed(Error::ReadsDiffer { len: 0x1_0000 }), "{}", chip.name);
            assert_eq!(rom.opcodes().last(), Some(&(Command::SpiFlashMd5 as u8)), "{}: nothing is asked after it", chip.name);
            assert_eq!(rom.arguments(Command::SpiFlashMd5), [[0, 0x1_0000, 0, 0]; 2], "{}", chip.name);
        }
    }
    let small = FlashParams::serial_nor(0x8000);
    let mut rom = chip();
    assert!(matches!(drive(&mut Session::read_flash(PORT, dialect(), small, 0, 64), &mut rom), Step::Read(_)));
    assert_eq!(rom.arguments(Command::SpiFlashMd5), [[0, 0x8000, 0, 0]; 3], "no more than the flash has");
}

/// **AN ESP32-P4's FLASH GETS ITS SUPPLY WHERE THE ROM LEAVES IT OFF**, from revision v3.1 on, by the changes that the chip table gives
/// and with its wait after them. Where the eFuse has the ROM do it, the supply that a visit left on is let go first, because the ROM of
/// v3.2 waits for it to come on. What the regulator was set to is back after the visit, and a second visit goes as the first one.
#[test]
fn an_esp32_p4s_flash_gets_its_supply_where_the_rom_leaves_it_off() {
    let supply = ESP32_P4_FLASH_SUPPLY;
    for (minor, burnt, changes) in [
        (0, false, None),
        (1, false, Some(supply.on)),
        (2, false, Some(supply.on)),
        (2, true, Some(supply.by_the_rom.before)),
        (3, true, Some(supply.by_the_rom.before)),
    ] {
        let mut rom = of(&ESP32_P4, minor);
        if burnt {
            rom.burn_the_supplys_efuse();
        }
        let found = [0x5011_51B8, 0x5011_51BC].map(|register| rom.word(register));
        for visit in 1..=2 {
            rom.requests.clear();
            for mut session in jobs(&ESP32_P4) {
                let end = drive(&mut session, &mut rom);
                assert!(!matches!(end, Step::Failed(_)), "v3.{minor}, burnt {burnt}, visit {visit}: {end:?}");
            }
            let made = rom.arguments(Command::WriteReg);
            let wanted: Vec<u32> = changes
                .unwrap_or_default()
                .iter()
                .flat_map(|change| [change.register, change.set, change.set | change.clear, change.wait_us])
                .collect();
            assert_eq!(made.len(), if changes.is_some() { 6 } else { 3 }, "v3.{minor}: the watchdogs, and the supply where it is off");
            assert!(changes.is_none() || made[1] == wanted, "v3.{minor}, burnt {burnt}: {:x?}", made[1]);
        }
        assert_eq!([0x5011_51B8, 0x5011_51BC].map(|register| rom.word(register)), found, "v3.{minor}: the regulator is as it was");
    }
    let (mut session, mut rom) = (Session::read_flash(PORT, dialect(), PARAMS, 0, 64), chip());
    let mut waited = Vec::new();
    loop {
        match session.poll() {
            Step::Do(Action::Write(bytes)) => rom.receive(&bytes),
            Step::Do(Action::SetDtr(on)) => rom.set_dtr(on),
            Step::Do(Action::SetRts(on)) => rom.set_rts(on),
            Step::Do(Action::Delay(ms)) => waited.push((rom.opcodes().last().copied(), ms)),
            Step::Do(Action::Reopen { .. }) => {}
            Step::Await { .. } => {
                let mut buffer = [0; 100];
                let got = rom.send(&mut buffer);
                session.feed(&buffer[..got]);
            }
            _ => break,
        }
    }
    assert!(waited.contains(&(Some(Command::WriteReg as u8), 2)), "the flash is not attached before it is ready: {waited:?}");
}

/// **AN ANSWER THAT IS TOO SHORT FOR ITS COMMAND STOPS THE SESSION, NAMING THE COMMAND**, and so does a refusal in the middle of a
/// read.
#[test]
fn an_answer_that_is_too_short_for_its_command_stops_the_session() {
    let digest = crate::digest::md5_hex(b"the flash's start");
    let short = |command: Command, mut session: Session| {
        let answer = loop {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let asked = crate::unescape(&bytes[1..bytes.len() - 1])[1];
                    let data: &[u8] = match asked {
                        _ if asked == command as u8 => &[1, 2, 3],
                        _ if asked == Command::SpiFlashMd5 as u8 => &digest,
                        _ => &[],
                    };
                    session.feed(&ok_response(asked, data, StatusLen::FOUR));
                }
                Step::Do(_) | Step::Await { .. } => {}
                done => break done,
            }
        };
        assert_eq!(answer, Step::Failed(Error::Unexpected { command: command as u8, len: 3 }));
    };
    short(Command::GetSecurityInfo, Session::identify(PORT, &ESP32_P4, dialect()));
    short(Command::ReadFlash, Session::read_flash(PORT, dialect(), PARAMS, 0, 64));
    short(Command::SpiFlashMd5, Session::digest_of(PORT, dialect(), PARAMS, 0, 64));
    let mut rom = chip();
    rom.refuses = alloc::vec![(Command::ReadFlash as u8, 1, 0x09)];
    let refused = drive(&mut Session::read_flash(PORT, dialect(), PARAMS, 0, 200), &mut rom);
    assert_eq!(refused, Step::Failed(Error::Rejected { command: Command::ReadFlash as u8, error: 0x09 }));
}

/// **A ROM THAT GOES QUIET AFTER IT HAS ANSWERED IS NOT SAID TO BE OUT OF ITS LOADER**: the refusal names the command that it
/// left unanswered. Only a chip that never answered may be one that never came into its loader.
#[test]
fn a_rom_that_goes_quiet_after_it_has_answered_is_not_said_to_be_out_of_its_loader() {
    let write = || Session::write_flash_compressed(PORT, dialect(), PARAMS, 0, alloc::vec![7; 100], deflate::Method::Fixed);
    let mut whole = chip();
    assert!(matches!(drive(&mut write(), &mut whole), Step::Done { .. }));
    for command in [
        Command::WriteReg,
        Command::ReadReg,
        Command::SpiAttach,
        Command::SpiFlashMd5,
        Command::FlashDeflBegin,
        Command::FlashDeflData,
    ] {
        let mut rom = chip();
        rom.quiet_after = whole.opcodes().iter().position(|opcode| *opcode == command as u8);
        let Step::Failed(why) = drive(&mut write(), &mut rom) else { panic!("the write ended") };
        assert_eq!(why, Error::WentQuiet { command: command as u8 });
        let said = alloc::format!("{why}");
        assert!(said.contains(command.name()) && !said.contains("SYNC"), "{said}");
    }
    let mut rom = chip();
    rom.deaf = true;
    let never = drive(&mut Session::identify(PORT, &ESP32_P4, dialect()), &mut rom);
    assert_eq!(never, Step::Failed(Error::NoResponse));
}
