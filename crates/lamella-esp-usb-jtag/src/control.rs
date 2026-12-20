//! The JTAG interface's control requests, and the capabilities descriptor it describes itself with
//! (ESP32-C6 Technical Reference Manual, version 1.2, section 32.3.6, Tables 32.3-4 and 32.3-5).

use core::fmt;

/// `VEND_JTAG_SETDIV`: a vendor request to the device, `wValue` the TCK divider, `wIndex` the
/// interface, no data stage.
pub const VEND_JTAG_SETDIV: u8 = 0;
/// `VEND_JTAG_SETIO`: a vendor request to the device, `wValue` the lines to drive ([`IoLines`]),
/// `wIndex` the interface, no data stage. It drives the lines directly, around the command processor.
pub const VEND_JTAG_SETIO: u8 = 1;
/// `VEND_JTAG_GETTDO`: a vendor request from the device, `wValue` 0, `wIndex` the interface, one byte
/// returned whose least significant bit is TDO, read directly, around the response capture unit.
pub const VEND_JTAG_GETTDO: u8 = 2;
/// The standard `GET_DESCRIPTOR` request's `wValue` that asks the device for its JTAG capabilities
/// descriptor, with `wIndex` 0 and `wLength` 256.
pub const CAPABILITIES_DESCRIPTOR: u16 = 0x2000;
/// The `wLength` the manual gives for the capabilities descriptor request.
pub const CAPABILITIES_REQUEST_LENGTH: usize = 256;

/// The lines `VEND_JTAG_SETIO` drives, encoded in its `wValue` as `11'b0, srst, trst, tck, tms, tdi`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoLines {
    /// TDI, bit 0.
    pub tdi: bool,
    /// TMS, bit 1.
    pub tms: bool,
    /// TCK, bit 2.
    pub tck: bool,
    /// TRST, bit 3.
    pub trst: bool,
    /// SRST, bit 4.
    pub srst: bool,
}

impl IoLines {
    /// The request's `wValue`.
    pub const fn value(self) -> u16 {
        (self.tdi as u16) | ((self.tms as u16) << 1) | ((self.tck as u16) << 2) | ((self.trst as u16) << 3)
            | ((self.srst as u16) << 4)
    }
}

/// What the capabilities descriptor says, as far as this crate reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// The descriptor's structure version, byte 0: 1 in the manual.
    pub version: u8,
    /// The speed capability, if the descriptor carries one.
    pub speed: Option<SpeedCapability>,
    /// The type of every capability structure the descriptor carries, in order, the ones this crate
    /// does not read among them.
    pub structure_types: Vec<u8>,
}

/// The speed capability structure, type 1: the base clock TCK is divided from, and the dividers
/// `VEND_JTAG_SETDIV` accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeedCapability {
    /// The base clock, in hertz; the descriptor carries it in 10 kHz units. The manual notes that the
    /// fastest TCK is half of it.
    pub base_clock_hz: u32,
    /// The smallest divider `VEND_JTAG_SETDIV` accepts.
    pub min_divider: u16,
    /// The largest divider `VEND_JTAG_SETDIV` accepts.
    pub max_divider: u16,
}

impl SpeedCapability {
    /// The TCK rate a divider gives: the base clock divided by it, and never faster than half the base
    /// clock, the fastest TCK the manual gives.
    pub const fn tck_hz(self, divider: u16) -> u32 {
        let divider = if divider < 2 { 2 } else { divider as u32 };
        self.base_clock_hz / divider
    }
}

/// Why a capabilities descriptor could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapabilityError {
    /// Fewer bytes than the two-byte header, or than the total length the header states.
    Short {
        /// The bytes needed.
        needed: usize,
        /// The bytes there were.
        got: usize,
    },
    /// A structure's length is below its own two-byte header, or runs past the total length.
    BadStructure {
        /// Where the structure starts.
        offset: usize,
        /// The length it states.
        length: u8,
    },
}

impl fmt::Display for CapabilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CapabilityError::Short { needed, got } => {
                write!(f, "the JTAG capabilities descriptor is {got} bytes, short of the {needed} it needs")
            }
            CapabilityError::BadStructure { offset, length } => write!(
                f,
                "the JTAG capabilities descriptor's structure at byte {offset} states a length of {length}, \
                 which does not fit"
            ),
        }
    }
}

impl std::error::Error for CapabilityError {}

/// The speed capability structure's type.
const SPEED_CAPABILITY: u8 = 1;

/// Reads a capabilities descriptor, as the device returns it to the `GET_DESCRIPTOR` request with
/// `wValue` [`CAPABILITIES_DESCRIPTOR`].
///
/// Byte 0 is the structure version and byte 1 the total length; capability structures follow, each a
/// type byte and a length byte that counts both, then its fields, every 16-bit field little-endian.
/// A structure of a type this crate does not read is skipped by its length, so a later chip's
/// descriptor with more of them still reads.
///
/// # Errors
/// [`CapabilityError`] for a descriptor shorter than its header or its stated length, or a structure
/// whose length does not fit.
pub fn parse_capabilities(bytes: &[u8]) -> Result<Capabilities, CapabilityError> {
    if bytes.len() < 2 {
        return Err(CapabilityError::Short { needed: 2, got: bytes.len() });
    }
    let total = usize::from(bytes[1]);
    if bytes.len() < total {
        return Err(CapabilityError::Short { needed: total, got: bytes.len() });
    }
    let mut capabilities = Capabilities { version: bytes[0], speed: None, structure_types: Vec::new() };
    let mut at = 2;
    while at + 2 <= total {
        let (kind, length) = (bytes[at], bytes[at + 1]);
        if length < 2 || at + usize::from(length) > total {
            return Err(CapabilityError::BadStructure { offset: at, length });
        }
        capabilities.structure_types.push(kind);
        if kind == SPEED_CAPABILITY && length >= 8 {
            let word = |offset: usize| u16::from_le_bytes([bytes[at + offset], bytes[at + offset + 1]]);
            capabilities.speed = Some(SpeedCapability {
                base_clock_hz: u32::from(word(2)) * 10_000,
                min_divider: word(4),
                max_divider: word(6),
            });
        }
        at += usize::from(length);
    }
    Ok(capabilities)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_c6_descriptor_in_the_manual_reads_as_a_48_mhz_base_clock() {
        let descriptor = [1, 10, 1, 8, 0xC0, 0x12, 1, 0, 255, 0];
        let capabilities = parse_capabilities(&descriptor).unwrap();
        assert_eq!(capabilities.version, 1);
        assert_eq!(capabilities.structure_types, [1]);
        let speed = capabilities.speed.unwrap();
        assert_eq!(speed, SpeedCapability { base_clock_hz: 48_000_000, min_divider: 1, max_divider: 255 });
        assert_eq!(speed.tck_hz(2), 24_000_000);
        assert_eq!(speed.tck_hz(1), 24_000_000);
        assert_eq!(speed.tck_hz(48), 1_000_000);
    }

    #[test]
    fn an_unknown_structure_is_skipped_by_its_length() {
        let descriptor = [1, 15, 7, 5, 0xAA, 0xBB, 0xCC, 1, 8, 0xC0, 0x12, 1, 0, 255, 0, 0xEE];
        let capabilities = parse_capabilities(&descriptor).unwrap();
        assert_eq!(capabilities.structure_types, [7, 1]);
        assert_eq!(capabilities.speed.unwrap().max_divider, 255);
    }

    #[test]
    fn a_short_or_overlong_descriptor_is_refused() {
        assert_eq!(parse_capabilities(&[1]), Err(CapabilityError::Short { needed: 2, got: 1 }));
        assert_eq!(parse_capabilities(&[1, 10, 1, 8]), Err(CapabilityError::Short { needed: 10, got: 4 }));
        assert_eq!(
            parse_capabilities(&[1, 6, 1, 8, 0, 0]),
            Err(CapabilityError::BadStructure { offset: 2, length: 8 })
        );
        assert_eq!(
            parse_capabilities(&[1, 4, 1, 1]),
            Err(CapabilityError::BadStructure { offset: 2, length: 1 })
        );
    }

    #[test]
    fn the_io_lines_pack_into_the_low_five_bits() {
        assert_eq!(IoLines { tdi: true, ..IoLines::default() }.value(), 0b00001);
        assert_eq!(IoLines { srst: true, tck: true, ..IoLines::default() }.value(), 0b10100);
        let all = IoLines { tdi: true, tms: true, tck: true, trst: true, srst: true };
        assert_eq!(all.value(), 0b11111);
    }
}
