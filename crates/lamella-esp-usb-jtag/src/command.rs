//! The command stream: JTAG operations as the nibble commands of the controller's JTAG command
//! processor, run-length compressed, split into transfers the response capture unit can hold, and the
//! captured bits unpacked again.
//!
//! The command set, its packing and the capture format are the ESP32-C6 Technical Reference Manual's
//! (version 1.2), sections 32.3.3 to 32.3.5.

use lamella_jtag::Bits;

/// `CMD_CLK`, `0 cap tms tdi`: sets TDI and TMS and pulses TCK once, capturing TDO when `cap` is set.
const CMD_CLK: u8 = 0x0;
/// `CMD_RST`, `1 0 0 srst`: sets the SRST line, which resets the chip's digital system while high.
const CMD_RST: u8 = 0x8;
/// `CMD_FLUSH`, `1 0 1 0`: makes the bits captured so far available to the host.
const CMD_FLUSH: u8 = 0xA;
/// `CMD_REP`, `1 1 R1 R0`: repeats the last command that was not a `CMD_REP`.
const CMD_REP: u8 = 0xC;

/// The most `CMD_REP` commands one clock command is followed by.
///
/// A run of `CMD_REP`s repeats the command before them `(R1 x 2 + R0) x 4^k` more times for the k-th
/// of them, counting from 0, so the run spells the extra count in base 4, least significant digit
/// first (section 32.3.3). Four digits repeat a command up to 255 more times; a longer run of clocks
/// starts again with the command itself.
pub const MAX_REPEAT_DIGITS: usize = 4;

/// The most clocks one clock command and its `CMD_REP`s carry.
pub const MAX_CLOCKS_PER_COMMAND: u32 = 1 << (2 * MAX_REPEAT_DIGITS);

/// The capture data the response capture unit holds before the host must read it: two buffers of 64
/// bytes. Past that, the command stream pauses until the host reads (section 32.3.5).
pub const CAPTURE_BUFFER_BITS: usize = 2 * 64 * 8;

/// One command, with the `CMD_REP`s that repeat it: the unit a stream is split at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unit {
    nibbles: [u8; 1 + MAX_REPEAT_DIGITS],
    len: u8,
    /// The TDO bits this unit captures.
    captured: u32,
    /// Whether this unit is a `CMD_FLUSH`, which ends a group of captured bits.
    flush: bool,
}

impl Unit {
    fn single(nibble: u8) -> Self {
        let mut nibbles = [0; 1 + MAX_REPEAT_DIGITS];
        nibbles[0] = nibble;
        Self { nibbles, len: 1, captured: 0, flush: nibble == CMD_FLUSH }
    }

    fn nibbles(&self) -> &[u8] {
        &self.nibbles[..usize::from(self.len)]
    }
}

/// A clock command's nibble.
const fn clock_nibble(tms: bool, tdi: bool, capture: bool) -> u8 {
    CMD_CLK | ((capture as u8) << 2) | ((tms as u8) << 1) | tdi as u8
}

/// A sequence of JTAG operations, built up and then split into transfers.
///
/// Adjacent clocks with the same TMS, TDI and capture merge into one command and its `CMD_REP`s. A
/// `CMD_REP` follows only a clock command, never a flush or a reset: repeating a `CMD_FLUSH` that way
/// may leave the device unresponsive until a USB reset (section 32.3.3).
#[derive(Clone, Debug, Default)]
pub struct CommandStream {
    units: Vec<Unit>,
    /// The clock command being accumulated, and how many clocks it has so far.
    pending: Option<(u8, u32)>,
}

impl CommandStream {
    /// An empty stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the stream holds no command.
    pub fn is_empty(&self) -> bool {
        self.units.is_empty() && self.pending.is_none()
    }

    /// Adds `count` TCK cycles with TMS at `tms` and TDI at `tdi`, capturing TDO on each when `capture`.
    pub fn clock(&mut self, tms: bool, tdi: bool, capture: bool, count: u32) {
        if count == 0 {
            return;
        }
        let nibble = clock_nibble(tms, tdi, capture);
        match &mut self.pending {
            Some((pending, clocks)) if *pending == nibble => *clocks = clocks.saturating_add(count),
            _ => {
                self.close_pending();
                self.pending = Some((nibble, count));
            }
        }
    }

    /// Adds a command setting the SRST line: high resets the chip's digital system, though not the
    /// USB-Serial-JTAG controller itself (section 32.3.3).
    pub fn system_reset(&mut self, asserted: bool) {
        self.close_pending();
        self.units.push(Unit::single(CMD_RST | asserted as u8));
    }

    /// Adds a `CMD_FLUSH`, which sends the bits captured so far to the host, at once rather than when
    /// a transfer ends.
    pub fn flush(&mut self) {
        self.close_pending();
        self.units.push(Unit::single(CMD_FLUSH));
    }

    /// The TDO bits the stream captures.
    pub fn captured_bits(&self) -> usize {
        let closed: usize = self.units.iter().map(|unit| unit.captured as usize).sum();
        let pending = match self.pending {
            Some((nibble, clocks)) if (nibble & 0x4) != 0 => clocks as usize,
            _ => 0,
        };
        closed + pending
    }

    /// Splits the stream into transfers that each capture at most `max_capture_bits` bits, each
    /// ending with a `CMD_FLUSH` so its captured bits come back before the next is sent, and each a
    /// whole number of bytes, two commands to a byte, the first in the high nibble.
    ///
    /// A transfer whose commands come to an odd number of nibbles ends with a second `CMD_FLUSH`, which
    /// section 32.3.3 allows for that purpose.
    ///
    /// # Panics
    /// If `max_capture_bits` is less than [`MAX_CLOCKS_PER_COMMAND`], the most one command captures.
    pub fn into_transfers(mut self, max_capture_bits: usize) -> Vec<Transfer> {
        assert!(
            max_capture_bits >= MAX_CLOCKS_PER_COMMAND as usize,
            "a transfer must hold at least one command's {MAX_CLOCKS_PER_COMMAND} captured bits"
        );
        self.close_pending();
        let mut transfers = Vec::new();
        let mut current = TransferBuilder::default();
        for unit in self.units {
            if current.captured + unit.captured as usize > max_capture_bits {
                transfers.push(std::mem::take(&mut current).finish());
            }
            current.push(unit);
        }
        if !current.nibbles.is_empty() {
            transfers.push(current.finish());
        }
        transfers
    }

    /// Turns the clock command being accumulated into units.
    fn close_pending(&mut self) {
        let Some((nibble, mut clocks)) = self.pending.take() else { return };
        let captures = (nibble & 0x4) != 0;
        while clocks > 0 {
            let here = clocks.min(MAX_CLOCKS_PER_COMMAND);
            clocks -= here;
            let mut unit = Unit::single(nibble);
            let mut extra = here - 1;
            while extra > 0 {
                unit.nibbles[usize::from(unit.len)] = CMD_REP | (extra & 0x3) as u8;
                unit.len += 1;
                extra >>= 2;
            }
            unit.captured = if captures { here } else { 0 };
            self.units.push(unit);
        }
    }
}

/// One transfer of commands to the JTAG interface's OUT endpoint, and what its capture returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    /// The commands, two to a byte, the first in the high nibble.
    pub bytes: Vec<u8>,
    /// The bits captured between consecutive flushes, in order: each group comes back packed into
    /// whole bytes, its last byte padded.
    pub groups: Vec<usize>,
}

impl Transfer {
    /// How many bytes the response capture unit sends back for this transfer: each group's bits packed
    /// eight to a byte.
    pub fn response_len(&self) -> usize {
        self.groups.iter().map(|bits| bits.div_ceil(8)).sum()
    }

    /// The bits captured, in the order captured, appended to `out`, from the bytes the host read back
    /// for this transfer, concatenated in the order they arrived.
    ///
    /// Each byte holds eight captured bits, the earliest in its least significant bit (section 32.3.5),
    /// and each group's last byte is padded.
    ///
    /// # Errors
    /// The number of bytes expected, when `response` holds a different number.
    pub fn unpack(&self, response: &[u8], out: &mut Bits) -> Result<(), usize> {
        let expected = self.response_len();
        if response.len() != expected {
            return Err(expected);
        }
        let mut at = 0;
        for &bits in &self.groups {
            let bytes = bits.div_ceil(8);
            out.extend_packed(&response[at..at + bytes], bits);
            at += bytes;
        }
        Ok(())
    }
}

/// A transfer being assembled.
#[derive(Default)]
struct TransferBuilder {
    nibbles: Vec<u8>,
    groups: Vec<usize>,
    /// Bits captured since the last flush.
    open_group: usize,
    /// Bits captured in this transfer.
    captured: usize,
}

impl TransferBuilder {
    fn push(&mut self, unit: Unit) {
        self.nibbles.extend_from_slice(unit.nibbles());
        self.open_group += unit.captured as usize;
        self.captured += unit.captured as usize;
        if unit.flush {
            self.close_group();
        }
    }

    fn close_group(&mut self) {
        if self.open_group > 0 {
            self.groups.push(self.open_group);
        }
        self.open_group = 0;
    }

    fn finish(mut self) -> Transfer {
        self.nibbles.push(CMD_FLUSH);
        self.close_group();
        if self.nibbles.len() % 2 == 1 {
            self.nibbles.push(CMD_FLUSH);
        }
        let bytes = self.nibbles.chunks(2).map(|pair| (pair[0] << 4) | pair[1]).collect();
        Transfer { bytes, groups: self.groups }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The nibbles of a transfer's bytes, high nibble first.
    fn nibbles_of(bytes: &[u8]) -> Vec<u8> {
        bytes.iter().flat_map(|byte| [byte >> 4, byte & 0xf]).collect()
    }

    /// Section 32.3.4's example: command 1 twice, then command 3 51 times, is the byte stream
    /// 0x0D 0x5E 0xCF. The example labels command 3, nibble `0x5`, as cap 1, tms 1, tdi 0; Table 32.3-3,
    /// which this crate follows, makes `0x5` cap 1, tms 0, tdi 1.
    #[test]
    fn the_manuals_cmd_rep_example_encodes_to_its_byte_stream() {
        let mut stream = CommandStream::new();
        stream.clock(false, false, false, 2);
        stream.clock(false, true, true, 51);
        stream.close_pending();
        let nibbles: Vec<u8> = stream.units.iter().flat_map(|unit| unit.nibbles().to_vec()).collect();
        assert_eq!(nibbles, [0x0, 0xD, 0x5, 0xE, 0xC, 0xF]);
        let bytes: Vec<u8> = nibbles.chunks(2).map(|pair| (pair[0] << 4) | pair[1]).collect();
        assert_eq!(bytes, [0x0D, 0x5E, 0xCF]);
        assert_eq!(stream.captured_bits(), 51);
    }

    #[test]
    fn adjacent_clocks_merge_and_a_change_of_any_line_starts_a_new_command() {
        let mut stream = CommandStream::new();
        stream.clock(false, true, false, 1);
        stream.clock(false, true, false, 3);
        stream.clock(false, false, false, 1);
        stream.clock(false, false, true, 1);
        stream.close_pending();
        let nibbles: Vec<u8> = stream.units.iter().flat_map(|unit| unit.nibbles().to_vec()).collect();
        assert_eq!(nibbles, [0x1, 0xF, 0x0, 0x4]);
    }

    #[test]
    fn a_long_run_restarts_with_the_command_after_four_repeat_digits() {
        let mut stream = CommandStream::new();
        stream.clock(true, true, false, MAX_CLOCKS_PER_COMMAND + 2);
        stream.close_pending();
        let nibbles: Vec<u8> = stream.units.iter().flat_map(|unit| unit.nibbles().to_vec()).collect();
        assert_eq!(nibbles, [0x3, 0xF, 0xF, 0xF, 0xF, 0x3, 0xD]);
    }

    #[test]
    fn a_repeat_never_follows_a_flush_or_a_reset() {
        let mut stream = CommandStream::new();
        stream.clock(false, false, true, 9);
        stream.flush();
        stream.system_reset(true);
        stream.system_reset(false);
        stream.clock(false, false, false, 5);
        for transfer in stream.into_transfers(CAPTURE_BUFFER_BITS / 2) {
            let nibbles = nibbles_of(&transfer.bytes);
            for pair in nibbles.windows(2) {
                let after_non_clock = (pair[0] & 0x8) != 0 && (pair[0] & 0xC) != CMD_REP;
                assert!(!(after_non_clock && (pair[1] & 0xC) == CMD_REP), "{nibbles:x?}");
            }
        }
    }

    #[test]
    fn a_transfer_ends_with_a_flush_and_is_padded_to_whole_bytes_with_another() {
        let mut stream = CommandStream::new();
        stream.clock(false, false, true, 1);
        let transfers = stream.into_transfers(CAPTURE_BUFFER_BITS / 2);
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].bytes, [0x4A]);
        assert_eq!(transfers[0].groups, [1]);
        let mut stream = CommandStream::new();
        stream.clock(false, false, false, 1);
        stream.clock(true, false, false, 1);
        let transfers = stream.into_transfers(CAPTURE_BUFFER_BITS / 2);
        assert_eq!(transfers[0].bytes, [0x02, 0xAA]);
        assert!(transfers[0].groups.is_empty());
    }

    #[test]
    fn captures_are_split_so_no_transfer_overfills_its_limit() {
        let mut stream = CommandStream::new();
        for index in 0..2000u32 {
            stream.clock(false, index % 3 == 0, true, 1);
        }
        let transfers = stream.into_transfers(512);
        let total: usize = transfers.iter().flat_map(|t| t.groups.iter()).sum();
        assert_eq!(total, 2000);
        assert!(transfers.iter().all(|t| t.groups.iter().sum::<usize>() <= 512));
        assert_eq!(transfers.len(), 4);
    }

    #[test]
    fn a_flush_inside_a_transfer_starts_a_new_group() {
        let mut stream = CommandStream::new();
        stream.clock(false, false, true, 3);
        stream.flush();
        stream.clock(false, true, true, 10);
        let transfers = stream.into_transfers(CAPTURE_BUFFER_BITS / 2);
        assert_eq!(transfers[0].groups, [3, 10]);
        assert_eq!(transfers[0].response_len(), 1 + 2);
        let mut bits = Bits::new();
        transfers[0].unpack(&[0b0000_0101, 0xFF, 0b0000_0011], &mut bits).unwrap();
        assert_eq!(bits.len(), 13);
        assert_eq!(bits.value(0, 3), 0b101);
        assert_eq!(bits.value(3, 10), 0x3FF);
        assert_eq!(transfers[0].unpack(&[0, 0], &mut bits), Err(3));
    }
}
