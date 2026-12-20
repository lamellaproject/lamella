//! The IDCODE register: who designed a TAP's part, which part, and which version of it.

use core::fmt;

/// A TAP's IDCODE register value, laid out as the RISC-V Debug Specification 1.0, section 6.1.3, gives
/// it after IEEE Std 1149.1: version in bits 31:28, part number in 27:12, the designer's JEP106
/// manufacturer id in 11:1, and bit 0 always 1.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Idcode(pub u32);

impl Idcode {
    /// The version of the part, bits 31:28.
    pub const fn version(self) -> u8 {
        (self.0 >> 28) as u8
    }

    /// The designer's part number, bits 27:12.
    pub const fn part_number(self) -> u16 {
        (self.0 >> 12) as u16
    }

    /// The designer's manufacturer id, bits 11:1.
    pub const fn manufacturer(self) -> Jep106 {
        Jep106 { continuation: ((self.0 >> 8) & 0xf) as u8, identity: ((self.0 >> 1) & 0x7f) as u8 }
    }

    /// Whether the value can be an IDCODE: bit 0 set, and a manufacturer identity other than `0x7f`,
    /// which JEP106 never assigns because it is the continuation code itself.
    pub const fn is_plausible(self) -> bool {
        self.0 & 1 == 1 && (self.0 >> 1) & 0x7f != 0x7f
    }
}

impl fmt::Debug for Idcode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let maker = self.manufacturer();
        write!(
            f,
            "Idcode({:#010x}: version {}, part {:#06x}, manufacturer bank {} id {:#04x})",
            self.0,
            self.version(),
            self.part_number(),
            maker.continuation,
            maker.identity
        )
    }
}

/// A JEP106 manufacturer id as an IDCODE carries it: the identity code's low seven bits, and how many
/// continuation codes (`0x7f`) precede it in the full code, modulo 16 (RISC-V Debug Specification 1.0,
/// section 6.1.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Jep106 {
    /// How many continuation codes precede the identity code, modulo 16.
    pub continuation: u8,
    /// The identity code's low seven bits, its parity bit dropped.
    pub identity: u8,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fields_come_from_their_bits() {
        let id = Idcode(0x1234_5ABD);
        assert_eq!(id.version(), 0x1);
        assert_eq!(id.part_number(), 0x2345);
        assert_eq!(id.manufacturer(), Jep106 { continuation: 0xA, identity: 0x5E });
        assert!(id.is_plausible());
    }

    #[test]
    fn an_even_value_and_the_continuation_code_are_not_plausible() {
        assert!(!Idcode(0x1234_5ABC).is_plausible());
        assert!(!Idcode(0xFFFF_FFFF).is_plausible());
        assert!(!Idcode(0x0000_00FF).is_plausible());
    }
}
