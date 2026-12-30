//! A model of a chip's ROM in its serial loader, with a flash behind it: what a session speaks to where no chip
//! is attached.
//!
//! The model takes the bytes and the two control signals that a host sends, and answers as the ROM does. Its
//! flash behaves as NOR flash: an erase sets whole sectors to FFh, and a write only clears bits. It keeps each
//! request and everything that happened to the flash, in order, for a test to look at.

use alloc::string::String;
use alloc::vec::Vec;

use lamella_esp_chip::{EspChip, FlashSupply};

use crate::{checksum, frame, md5, md5_hex, Command, FrameReader, ResetInto, HEADER_LEN};

/// The largest packet of data that the ROM takes with one request.
const MOST_DATA: u32 = 0x1800;
/// How many bytes of a compressed write the ROM inflates before it writes them to the flash.
const WINDOW: usize = 32 * 1024;
/// The most bytes that one request reads from the flash.
const MOST_READ: u32 = 64;
/// How many bytes one packet of the chip's own USB port holds.
const PACKET: usize = 64;
/// The key that unlocks a watchdog's registers.
const WATCHDOG_KEY: u32 = 0x50D8_3AA1;
/// The RTC watchdog's enable, in its configuration, the first of its registers.
const WATCHDOG_RUNS: u32 = 1 << 31;

/// The registers that switch the supply of an ESP32-P4's flash, with the bits that the model looks at.
mod regulator {
    /// The supply of the pads, one bit for each group.
    pub const PADS: (u32, u32) = (0x5011_010C, 0xFF);
    /// The flash regulator's control, whose bit 7 takes its mode from a register.
    pub const MODE: (u32, u32) = (0x5011_51B8, 0x4020_0100);
    pub const MODE_BY_REGISTER: u32 = 1 << 7;
    /// The flash regulator's analog control, whose bit 27 limits its current.
    pub const ANALOG: (u32, u32) = (0x5011_51BC, 0xB100_0000);
    pub const LIMITED: u32 = 1 << 27;
    /// The regulator's switch: bit 1 takes it over, and bit 0 is it.
    pub const SWITCH: (u32, u32) = (0x5011_53FC, 0x0250_1030);
    pub const ON: u32 = 0b11;
}

/// The ROM's error codes that the model answers with (the Serial Protocol document, "ROM Loader Errors").
mod error {
    pub const INVALID_FORMAT: u8 = 0x05;
    pub const FAILED: u8 = 0x06;
    pub const CHECKSUM: u8 = 0x07;
    pub const FLASH_WRITE: u8 = 0x08;
    pub const FLASH_READ: u8 = 0x09;
    pub const READ_LENGTH: u8 = 0x0A;
    pub const INFLATE: u8 = 0x0B;
    pub const ADLER: u8 = 0x0C;
    pub const PARAMETER: u8 = 0x64;
}

/// One thing that happened to the chip or to its flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The chip was reset, into its loader or into what its flash holds.
    Reset(ResetInto),
    /// Whole sectors were erased.
    Erased {
        /// Where in the flash they begin.
        offset: u32,
        /// How many bytes they take.
        len: u32,
    },
    /// Bytes were written.
    Written {
        /// Where in the flash they begin.
        offset: u32,
        /// How many.
        len: u32,
    },
}

/// What the chip is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// It runs what its flash holds, and answers no request.
    Running,
    /// Its ROM's loader waits for requests.
    Loader,
    /// Its ROM stopped at an exception: nothing answers until the next reset.
    Stopped,
}

/// A write that a declaration opened.
struct Write {
    compressed: Option<Inflater>,
    /// How many bytes of the inflated stream are in the flash already.
    written: usize,
    packets: u32,
    packet_size: u32,
    next: u32,
    offset: u32,
}

/// A chip whose ROM a host can bring into its serial loader, over the chip's own USB serial port.
pub struct Rom {
    /// The flash's bytes.
    pub flash: Vec<u8>,
    /// Each request the loader took, in order: its opcode and its data.
    pub requests: Vec<(u8, Vec<u8>)>,
    /// What happened, in order.
    pub events: Vec<Event>,
    /// The registers that a request reaches, each with the word it holds: eFuses, and registers that a reset over the
    /// chip's own USB serial port leaves as they are. A request for any other address stops the ROM, as an access to an
    /// address where the chip has nothing does.
    pub registers: Vec<(u32, u32)>,
    /// What the ROM answers when it is asked which chip it is in: the flags, how often flash encryption was
    /// changed, seven key purposes, the chip's number and its ROM's edition.
    pub security: [u8; 20],
    /// What the program in the flash sends after a reset into it.
    pub program_says: Vec<u8>,
    /// Never comes into the loader.
    pub deaf: bool,
    /// Requests that the loader refuses: the opcode, how many of it are taken first, and the error it answers.
    pub refuses: Vec<(u8, usize, u8)>,
    /// After how many requests the line goes quiet, as when a cable is pulled out.
    pub quiet_after: Option<usize>,
    /// The place of a byte whose lowest bit a write or an erase leaves at 0.
    pub stuck: Option<usize>,
    /// The flash gets no supply, whatever is switched: nothing is written or erased, and what is read is noise.
    pub flash_is_dead: bool,
    /// How many status bytes end an answer.
    pub status_bytes: usize,
    /// How many argument bytes a write's declaration has. The ROM refuses any other number.
    pub declaration: usize,
    name: &'static str,
    /// Where the RTC watchdog has its registers.
    rtc_watchdog: u32,
    /// How many requests the chip still takes until the RTC watchdog resets it, while that runs.
    left_running: Option<usize>,
    /// The chip's revision, as major * 100 + minor.
    revision: u16,
    /// How the flash gets its supply, on a revision whose ROM leaves it off in the loader.
    supply: Option<FlashSupply>,
    /// How often a flash without its supply was read.
    noise: usize,
    state: State,
    reader: FrameReader,
    answers: Vec<u8>,
    /// How many bytes at the end of `answers` a host does not get yet: they fill their packets, and no shorter packet has followed them.
    kept_back: usize,
    /// The value word of the last answer that had one: every later answer repeats it.
    value: u32,
    dtr: bool,
    rts: bool,
    download_flag: bool,
    attached: bool,
    described: Option<[u32; 6]>,
    write: Option<Write>,
}

impl Rom {
    /// `chip` with the MAC address `mac` and the revision vM.X that `revision` gives as (M, X), running a program,
    /// with `flash` behind it.
    #[must_use]
    pub fn new(chip: &EspChip, mac: [u8; 6], revision: (u8, u8), flash: Vec<u8>) -> Rom {
        let low = u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]]);
        let high = u32::from(u16::from_be_bytes([mac[0], mac[1]]));
        let number = chip.boot.map_or(0, |boot| u32::from(boot.chip_id));
        let mut security = [0; 20];
        security[12..16].copy_from_slice(&number.to_le_bytes());
        let serial = chip.rom_serial;
        let rtc_watchdog = chip.watchdogs.rtc;
        let (major, minor) = revision;
        let number_of_revision = u16::from(major) * 100 + u16::from(minor);
        let supply = serial.and_then(|serial| serial.flash_supply).filter(|supply| number_of_revision >= supply.off_from);
        let mut registers = alloc::vec![
            (chip.mac_low, low),
            (chip.mac_high, high),
            (chip.revision.register, revision_word(chip, revision)),
            (rtc_watchdog, 0),
            (rtc_watchdog + 0x18, 0),
            (rtc_watchdog + 0x1C, 0),
            (rtc_watchdog + 0x20, 0),
        ];
        if let Some(supply) = supply {
            registers.extend([regulator::PADS, regulator::MODE, regulator::ANALOG, regulator::SWITCH, (supply.by_the_rom.efuse.register, 0)]);
        }
        Rom {
            flash,
            requests: Vec::new(),
            events: Vec::new(),
            registers,
            security,
            program_says: Vec::new(),
            deaf: false,
            refuses: Vec::new(),
            quiet_after: None,
            stuck: None,
            flash_is_dead: false,
            status_bytes: serial.map_or(4, |serial| usize::from(serial.status_bytes)),
            declaration: if serial.is_none_or(|serial| serial.flash_begin_takes_fifth_word) { 20 } else { 16 },
            name: chip.name,
            rtc_watchdog,
            left_running: None,
            revision: number_of_revision,
            supply,
            noise: 0,
            state: State::Running,
            reader: FrameReader::new(),
            answers: Vec::new(),
            kept_back: 0,
            value: 0,
            dtr: false,
            rts: false,
            download_flag: false,
            attached: false,
            described: None,
            write: None,
        }
    }

    /// The opcodes of the requests the loader took, in order.
    #[must_use]
    pub fn opcodes(&self) -> Vec<u8> {
        self.requests.iter().map(|(command, _)| *command).collect()
    }

    /// The argument words of each request `command`, in order.
    #[must_use]
    pub fn arguments(&self, command: Command) -> Vec<Vec<u32>> {
        self.requests.iter().filter(|(made, _)| *made == command as u8).map(|(_, data)| words(data)).collect()
    }

    /// How many times the chip was reset into its loader.
    #[must_use]
    pub fn entered(&self) -> usize {
        self.events.iter().filter(|event| **event == Event::Reset(ResetInto::DownloadMode)).count()
    }

    /// Whether the chip runs what its flash holds.
    #[must_use]
    pub fn runs(&self) -> bool {
        self.state == State::Running
    }

    /// The program that the chip runs leaves the RTC watchdog running: it resets the chip out of its loader after
    /// `requests` requests, unless it is stopped before that. The real one counts time.
    pub fn leave_the_watchdog_running(&mut self, requests: usize) {
        self.left_running = Some(requests);
        self.set(self.rtc_watchdog, WATCHDOG_RUNS);
    }

    /// Burns the eFuse that has the ROM switch the flash's supply on itself, on a revision whose ROM leaves it off.
    pub fn burn_the_supplys_efuse(&mut self) {
        if let Some(supply) = self.supply {
            self.set(supply.by_the_rom.efuse.register, supply.by_the_rom.efuse.mask());
        }
    }

    /// Sets `bits` in the register at `address`.
    fn set(&mut self, address: u32, bits: u32) {
        self.registers.iter_mut().filter(|(at, _)| *at == address).for_each(|(_, word)| *word |= bits);
    }

    /// Whether every bit of `bits` is set in the register at `address`.
    fn are_set(&self, address: u32, bits: u32) -> bool {
        self.word(address).is_some_and(|word| word & bits == bits)
    }

    /// Whether the flash has its supply: the regulator is switched on, no longer limited, and in the mode that the
    /// eFuses give.
    fn flash_is_supplied(&self) -> bool {
        let switched = self.supply.is_none()
            || self.are_set(regulator::PADS.0, 1)
                && self.are_set(regulator::SWITCH.0, regulator::ON)
                && !self.are_set(regulator::ANALOG.0, regulator::LIMITED)
                && !self.are_set(regulator::MODE.0, regulator::MODE_BY_REGISTER);
        switched && !self.flash_is_dead
    }

    /// Attaches the flash. Where the eFuse asks for it, the ROM switches the supply on first and waits for it to come on.
    /// The ROM of v3.2 stands there for ever where the supply is on already, and a later one switches it off before that.
    fn attach(&mut self) {
        let by_the_rom = self.supply.map(|supply| supply.by_the_rom).filter(|by| self.revision >= by.from);
        if by_the_rom.is_some_and(|by| self.are_set(by.efuse.register, by.efuse.mask())) {
            if self.revision == 302 && self.are_set(regulator::SWITCH.0, regulator::ON) {
                self.state = State::Stopped;
                return;
            }
            self.set(regulator::SWITCH.0, regulator::ON);
        }
        self.attached = true;
    }

    /// The word that the register at `address` holds, or `None` where the chip has nothing.
    #[must_use]
    pub fn word(&self, address: u32) -> Option<u32> {
        self.registers.iter().find(|(at, _)| *at == address).map(|(_, word)| *word)
    }

    /// Moves up to `buffer`'s length of what the chip sent into `buffer`, and says how much.
    pub fn send(&mut self, buffer: &mut [u8]) -> usize {
        let take = (self.answers.len() - self.kept_back).min(buffer.len());
        buffer[..take].copy_from_slice(&self.answers[..take]);
        self.answers.drain(..take);
        take
    }

    /// Puts `bytes` into the chip's own USB port, which sends a packet once it is full, behind every newline, and at the end. The end of a
    /// transfer is a packet that is not full, so a host gets full ones only with a shorter one behind them, and the ROM sends no empty one.
    fn put(&mut self, bytes: &[u8]) {
        let mut packet = 0;
        for (n, byte) in bytes.iter().enumerate() {
            self.answers.push(*byte);
            self.kept_back += 1;
            packet += 1;
            if packet == PACKET {
                packet = 0;
            } else if *byte == b'\n' || n + 1 == bytes.len() {
                (packet, self.kept_back) = (0, 0);
            }
        }
    }

    /// The host sets data-terminal-ready.
    pub fn set_dtr(&mut self, on: bool) {
        self.signals(on, self.rts);
    }

    /// The host sets request-to-send.
    pub fn set_rts(&mut self, on: bool) {
        self.signals(self.dtr, on);
    }

    /// The chip's USB controller acts on a change of the two signals: data-terminal-ready alone sets the flag that
    /// sends the next reset into the loader, both clear take it back, and request-to-send alone resets the chip.
    fn signals(&mut self, dtr: bool, rts: bool) {
        if (dtr, rts) == (self.dtr, self.rts) {
            return;
        }
        (self.dtr, self.rts) = (dtr, rts);
        match (dtr, rts) {
            (true, false) => self.download_flag = true,
            (false, false) => self.download_flag = false,
            (false, true) if self.download_flag => self.reset(ResetInto::DownloadMode),
            (false, true) => self.reset(ResetInto::Flash),
            (true, true) => {}
        }
    }

    fn reset(&mut self, into: ResetInto) {
        self.events.push(Event::Reset(into));
        self.reader = FrameReader::new();
        (self.attached, self.described, self.write, self.value) = (false, None, None, 0);
        let mode = match into {
            ResetInto::DownloadMode => "0x48 (DOWNLOAD(USB/UART0/SPI))",
            ResetInto::Flash => "0x58 (SPI_FAST_FLASH_BOOT)",
        };
        let text = alloc::format!("ESP-ROM:{}\r\nrst:0x17 (CHIP_USB_UART_RESET),boot:{mode}\r\n", lowercase(self.name));
        self.put(text.as_bytes());
        if into == ResetInto::DownloadMode && !self.deaf {
            self.put(b"waiting for download\r\n");
            self.state = State::Loader;
        } else {
            self.state = State::Running;
            let says = self.program_says.clone();
            self.put(&says);
        }
    }

    /// Takes the bytes that the host wrote.
    pub fn receive(&mut self, bytes: &[u8]) {
        if self.state != State::Loader {
            return;
        }
        for body in self.reader.push(bytes) {
            if self.state != State::Loader || self.quiet_after.is_some_and(|most| self.requests.len() >= most) {
                return;
            }
            self.answer(&body);
        }
    }

    /// Answers one request.
    fn answer(&mut self, body: &[u8]) {
        if body.len() < HEADER_LEN || body[0] != 0 {
            return self.reply(body.get(1).copied().unwrap_or_default(), Err(error::INVALID_FORMAT));
        }
        let (command, data) = (body[1], &body[HEADER_LEN..]);
        if self.word(self.rtc_watchdog).is_some_and(|config| config & WATCHDOG_RUNS != 0)
            && let Some(left) = self.left_running
        {
            self.left_running = left.checked_sub(1);
            if left == 0 {
                return self.reset(ResetInto::Flash);
            }
        }
        let taken = self.requests.iter().filter(|(made, _)| *made == command).count();
        self.requests.push((command, data.to_vec()));
        let refused = self.refuses.iter().find(|(refused, after, _)| (*refused, *after) == (command, taken));
        let result = match refused {
            Some((_, _, error)) => Err(*error),
            None => self.perform(command, data, body[4]),
        };
        if self.state == State::Loader {
            self.reply(command, result);
        }
    }

    /// Sends the answer to `command`: the data, or an error in the status bytes. A SYNC is answered eight times.
    fn reply(&mut self, command: u8, result: Result<Vec<u8>, u8>) {
        let (data, status) = match result {
            Ok(data) => (data, [0, 0]),
            Err(error) => (Vec::new(), [1, error]),
        };
        let mut packet = alloc::vec![1, command];
        packet.extend_from_slice(&((data.len() + self.status_bytes) as u16).to_le_bytes());
        packet.extend_from_slice(&self.value.to_le_bytes());
        packet.extend_from_slice(&data);
        packet.extend_from_slice(&status);
        packet.resize(packet.len() + self.status_bytes - status.len(), 0);
        let framed = frame(&packet);
        for _ in 0..if command == Command::Sync as u8 { 8 } else { 1 } {
            self.put(&framed);
        }
    }

    /// Does what `command` asks, and gives the data of its answer.
    fn perform(&mut self, command: u8, data: &[u8], sum: u8) -> Result<Vec<u8>, u8> {
        let args = words(data);
        let secure = self.security[0] & 0b100 != 0;
        match Command::from_opcode(command) {
            Some(Command::Sync) => self.value = args.first().copied().unwrap_or_default(),
            Some(Command::GetSecurityInfo) => return Ok(self.security.to_vec()),
            Some(Command::SpiAttach) => self.attach(),
            Some(Command::SpiSetParams) => {
                self.described = Some(args.try_into().map_err(|_| error::INVALID_FORMAT)?);
            }
            Some(Command::FlashBegin) => self.declare(data.len(), &args, false)?,
            Some(Command::FlashData) => self.write_packet(data, sum)?,
            _ if secure => return Err(error::INVALID_FORMAT),
            Some(Command::ReadReg) => match args.first().and_then(|address| self.word(*address)) {
                Some(word) => self.value = word,
                None => self.state = State::Stopped,
            },
            Some(Command::WriteReg) => {
                if !args.chunks_exact(4).all(|entry| self.change(entry[0], entry[1], entry[2])) {
                    self.state = State::Stopped;
                }
            }
            Some(Command::FlashDeflBegin) => self.declare(data.len(), &args, true)?,
            Some(Command::FlashDeflData) => self.write_packet(data, sum)?,
            Some(Command::SpiFlashMd5) => return Ok(md5_hex(&self.seen(&args)?)),
            Some(Command::ReadFlash) => {
                if args.get(1).is_none_or(|len| *len > MOST_READ) {
                    return Err(error::READ_LENGTH);
                }
                let mut read = self.seen(&args)?;
                read.resize(MOST_READ as usize, 0);
                return Ok(read);
            }
            _ => return Err(error::INVALID_FORMAT),
        }
        Ok(Vec::new())
    }

    /// Gives the bits of `mask` in the register at `address` their values from `value`, as the ROM does for each entry of a
    /// request, and says whether the chip has that register. A watchdog's configuration takes nothing while the register
    /// that protects it does not hold the key.
    fn change(&mut self, address: u32, value: u32, mask: u32) -> bool {
        let protected_by = match address.wrapping_sub(self.rtc_watchdog) {
            0x00 => Some(self.rtc_watchdog + 0x18),
            0x1C => Some(self.rtc_watchdog + 0x20),
            _ => None,
        };
        let locked = protected_by.is_some_and(|key| self.word(key) != Some(WATCHDOG_KEY));
        let Some((_, word)) = self.registers.iter_mut().find(|(at, _)| *at == address) else {
            return false;
        };
        if !locked {
            *word = *word & !mask | value & mask;
        }
        true
    }

    /// What the ROM reads of the flash from the first word of `args` for as many bytes as the second says: what the flash
    /// holds, or noise from one that has no supply, which is another one each time.
    fn seen(&mut self, args: &[u32]) -> Result<Vec<u8>, u8> {
        let held = self.span(args)?.to_vec();
        if self.flash_is_supplied() {
            return Ok(held);
        }
        self.noise += 1;
        Ok((0..held.len()).map(|at| 0x24 ^ u8::from((at + 113 * self.noise) % 211 == 0)).collect())
    }

    /// The flash from the first word of `args` for as many bytes as the second says.
    fn span(&self, args: &[u32]) -> Result<&[u8], u8> {
        let [offset, len, ..] = args else {
            return Err(error::INVALID_FORMAT);
        };
        let size = self.size()?;
        let end = offset.checked_add(*len).filter(|end| *end <= size).ok_or(error::FLASH_READ)?;
        self.flash.get(*offset as usize..end as usize).ok_or(error::FLASH_READ)
    }

    /// The flash's size as the host described it, once the flash is attached and described.
    fn size(&self) -> Result<u32, u8> {
        self.described.filter(|_| self.attached).map(|params| params[1]).ok_or(error::FLASH_READ)
    }

    /// Takes a write's declaration: erases the sectors it covers, and waits for its packets.
    fn declare(&mut self, len: usize, args: &[u32], compressed: bool) -> Result<(), u8> {
        let [bytes, packets, packet_size, offset, ..] = *args else {
            return Err(error::INVALID_FORMAT);
        };
        if len != self.declaration || packet_size > MOST_DATA {
            return Err(error::INVALID_FORMAT);
        }
        if args.get(4).is_some_and(|encrypted| *encrypted != 0) {
            return Err(error::PARAMETER);
        }
        self.write = None;
        let size = self.size().map_err(|_| error::FAILED)?;
        let sector = self.described.map_or(0, |params| params[3]).max(1);
        if offset.checked_add(bytes).is_none_or(|end| end > size) || offset % sector != 0 {
            return Err(error::FAILED);
        }
        let erased = bytes.div_ceil(sector) * sector;
        let end = (offset + erased) as usize;
        let supplied = self.flash_is_supplied();
        let sectors = self.flash.get_mut(offset as usize..end).ok_or(error::FAILED)?;
        if supplied && erased != 0 {
            sectors.fill(0xFF);
            self.events.push(Event::Erased { offset, len: erased });
        }
        let compressed = compressed.then(Inflater::default);
        self.write = Some(Write { compressed, written: 0, packets, packet_size, next: 0, offset });
        Ok(())
    }

    /// Takes one packet of the open write.
    fn write_packet(&mut self, data: &[u8], sum: u8) -> Result<(), u8> {
        let (Some(header), Some(packet)) = (data.get(..16).map(words), data.get(16..)) else {
            return Err(error::INVALID_FORMAT);
        };
        let write = self.write.as_mut().ok_or(error::INVALID_FORMAT)?;
        let whole = write.compressed.is_some() || packet.len().is_multiple_of(4);
        if header[1] != write.next || header[0] > write.packet_size || header[0] as usize != packet.len() || !whole {
            return Err(error::INVALID_FORMAT);
        }
        write.next += 1;
        if checksum(packet) != sum {
            return Err(error::CHECKSUM);
        }
        let last = write.next == write.packets;
        let Some(inflater) = &mut write.compressed else {
            let offset = write.offset;
            write.offset += packet.len() as u32;
            let packet = packet.to_vec();
            return self.program(offset, &packet);
        };
        inflater.feed(packet)?;
        let mut pieces: Vec<Vec<u8>> = inflater.out[write.written..].chunks(WINDOW).map(<[u8]>::to_vec).collect();
        if !last && pieces.last().is_some_and(|piece| piece.len() < WINDOW) {
            pieces.pop();
        }
        let mut offset = write.offset + write.written as u32;
        write.written += pieces.iter().map(Vec::len).sum::<usize>();
        for mut piece in pieces {
            let partial = piece.len().next_multiple_of(4) - piece.len();
            piece.extend_from_slice(&[0x63, 0x93, 0x05][..partial]);
            let _ = self.program(offset, &piece);
            offset += piece.len() as u32;
        }
        Ok(())
    }

    /// Writes `bytes` to the flash at `offset`, and compares them with what it holds then.
    fn program(&mut self, offset: u32, bytes: &[u8]) -> Result<(), u8> {
        if !self.flash_is_supplied() {
            return Err(error::FLASH_WRITE);
        }
        let from = offset as usize;
        let cells = self.flash.get_mut(from..from + bytes.len()).ok_or(error::FLASH_WRITE)?;
        cells.iter_mut().zip(bytes).for_each(|(cell, byte)| *cell &= byte);
        if let Some(cell) = self.stuck.and_then(|at| cells.get_mut(at.checked_sub(from)?)) {
            *cell &= !1;
        }
        let took = *cells == *bytes;
        self.events.push(Event::Written { offset, len: bytes.len() as u32 });
        if took { Ok(()) } else { Err(error::FLASH_WRITE) }
    }

    /// The MD5 of `len` bytes of the flash from `offset`, for a test to compare with.
    #[must_use]
    pub fn digest(&self, offset: usize, len: usize) -> [u8; 16] {
        md5(&self.flash[offset..offset + len])
    }
}

/// The word that `chip` keeps the revision vM.X in, given as (M, X).
fn revision_word(chip: &EspChip, (major, minor): (u8, u8)) -> u32 {
    let field = chip.revision;
    let mut word = u32::from(minor) << field.minor.0;
    let mut left = major;
    for (shift, width) in field.major.iter().rev() {
        word |= u32::from(left & ((1 << width) - 1)) << shift;
        left >>= width;
    }
    word
}

/// `name` as the ROM's own first line has it: `ESP32-P4` is `esp32p4`.
fn lowercase(name: &str) -> String {
    name.chars().filter(|letter| *letter != '-').map(|letter| letter.to_ascii_lowercase()).collect()
}

/// `data` as little-endian words. Bytes after the last whole word are left out.
fn words(data: &[u8]) -> Vec<u32> {
    data.chunks_exact(4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect()
}

/// A zlib stream that is inflated as its bytes arrive (RFC 1950 and RFC 1951): the two kinds of block that this
/// crate's compressor writes, stored and with the fixed codes.
#[derive(Default)]
struct Inflater {
    input: Vec<u8>,
    /// The next bit of `input`.
    at: usize,
    begun: bool,
    block: Block,
    last: bool,
    done: bool,
    out: Vec<u8>,
}

/// The block that an [`Inflater`] is in.
#[derive(Default, Clone, Copy)]
enum Block {
    /// None: the next bits are a block's header, or the stream's end.
    #[default]
    Between,
    /// A stored block with this many bytes left.
    Stored(usize),
    /// A block with the fixed codes.
    Fixed,
}

impl Inflater {
    /// Takes more of the stream, and inflates as far as it goes.
    fn feed(&mut self, bytes: &[u8]) -> Result<(), u8> {
        self.input.extend_from_slice(bytes);
        loop {
            let before = self.at;
            match self.step() {
                Some(Ok(true)) => {}
                Some(Ok(false)) => return Ok(()),
                Some(Err(error)) => return Err(error),
                None => {
                    self.at = before;
                    return Ok(());
                }
            }
        }
    }

    /// The next `count` bits as a number, or `None` where the input ends before them.
    fn bits(&mut self, count: usize) -> Option<usize> {
        if self.at + count > self.input.len() * 8 {
            return None;
        }
        let mut value = 0;
        for bit in 0..count {
            value |= usize::from(self.input[(self.at + bit) / 8] >> ((self.at + bit) % 8) & 1) << bit;
        }
        self.at += count;
        Some(value)
    }

    /// The next `count` bits of a code, whose first bit is its highest.
    fn code(&mut self, count: usize) -> Option<usize> {
        (0..count).try_fold(0, |code, _| Some(code << 1 | self.bits(1)?))
    }

    /// Goes one step on: whether there is a next one.
    fn step(&mut self) -> Option<Result<bool, u8>> {
        if self.done {
            return Some(Ok(false));
        }
        if !self.begun {
            let (method, flags) = (self.bits(8)?, self.bits(8)?);
            if method & 0x0F != 8 || (method << 8 | flags) % 31 != 0 || flags & 0x20 != 0 {
                return Some(Err(error::INFLATE));
            }
            self.begun = true;
            return Some(Ok(true));
        }
        match self.block {
            Block::Between if self.last => {
                self.at = self.at.next_multiple_of(8);
                let sum = (0..4).try_fold(0u32, |sum, _| Some(sum << 8 | self.bits(8)? as u32))?;
                self.done = true;
                return Some(if sum == adler(&self.out) { Ok(false) } else { Err(error::ADLER) });
            }
            Block::Between => {
                let (last, kind) = (self.bits(1)? == 1, self.bits(2)?);
                self.block = match kind {
                    0 => {
                        self.at = self.at.next_multiple_of(8);
                        let (len, inverse) = (self.bits(16)?, self.bits(16)?);
                        if len ^ inverse != 0xFFFF {
                            return Some(Err(error::INFLATE));
                        }
                        Block::Stored(len)
                    }
                    1 => Block::Fixed,
                    _ => return Some(Err(error::INFLATE)),
                };
                self.last = last;
            }
            Block::Stored(0) => self.block = Block::Between,
            Block::Stored(left) => {
                let byte = self.bits(8)? as u8;
                self.out.push(byte);
                self.block = Block::Stored(left - 1);
            }
            Block::Fixed => return self.symbol().map(|step| step.map(|()| true)),
        }
        Some(Ok(true))
    }

    /// Takes one literal, one reference or the end of a block with the fixed codes.
    fn symbol(&mut self) -> Option<Result<(), u8>> {
        let seven = self.code(7)?;
        let symbol = if seven <= 0b001_0111 {
            256 + seven
        } else {
            let eight = seven << 1 | self.code(1)?;
            match eight {
                0b0011_0000..=0b1011_1111 => eight - 0b0011_0000,
                0b1100_0000..=0b1100_0111 => 280 + eight - 0b1100_0000,
                _ => 144 + (eight << 1 | self.code(1)?) - 0b1_1001_0000,
            }
        };
        match symbol {
            0..=255 => self.out.push(symbol as u8),
            256 => self.block = Block::Between,
            257..=285 => {
                let (length, extra) = match symbol - 257 {
                    code @ 0..=7 => (3 + code, 0),
                    28 => (258, 0),
                    code => {
                        let extra = code / 4 - 1;
                        (3 + ((4 + code % 4) << extra), extra)
                    }
                };
                let length = length + self.bits(extra)?;
                let (distance, extra) = match self.code(5)? {
                    code @ 0..=3 => (1 + code, 0),
                    code => {
                        let extra = code / 2 - 1;
                        (1 + ((2 + code % 2) << extra), extra)
                    }
                };
                let distance = distance + self.bits(extra)?;
                if distance > self.out.len() {
                    return Some(Err(error::INFLATE));
                }
                for _ in 0..length {
                    self.out.push(self.out[self.out.len() - distance]);
                }
            }
            _ => return Some(Err(error::INFLATE)),
        }
        Some(Ok(()))
    }
}

/// The checksum that ends a zlib stream (RFC 1950, section 8).
fn adler(bytes: &[u8]) -> u32 {
    let (low, high) = bytes.iter().fold((1u32, 0u32), |(low, high), byte| {
        let low = (low + u32::from(*byte)) % 65521;
        (low, (high + low) % 65521)
    });
    high << 16 | low
}

#[cfg(test)]
mod tests;
