//! What a hart says about itself: the Machine Information CSRs `mvendorid`, `marchid` and `mimpid`
//! (RISC-V Privileged Architecture 20211203, sections 3.1.2 to 3.1.4).

use lamella_jtag::Jep106;

use crate::{Dm, DmError, Dmi};

/// `mvendorid`: the JEDEC manufacturer ID of the provider of the core (section 3.1.2).
pub const MVENDORID: u16 = 0xf11;
/// `marchid`: the base microarchitecture of the hart (section 3.1.3).
pub const MARCHID: u16 = 0xf12;
/// `mimpid`: the version of the processor implementation (section 3.1.4).
pub const MIMPID: u16 = 0xf13;

/// A hart's Machine Information CSRs. Each reads 0 where the hart does not implement it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HartIdentity {
    /// `mvendorid`.
    pub vendor: u32,
    /// `marchid`.
    pub architecture: u32,
    /// `mimpid`.
    pub implementation: u32,
}

impl HartIdentity {
    /// The JEDEC manufacturer ID that `mvendorid` holds: its Bank field (bits 31:7) counts the
    /// continuation codes before the final byte, and its Offset field (bits 6:0) is that byte
    /// without its parity bit (section 3.1.2). `None` for 0, which says the field is not
    /// implemented or the implementation is non-commercial, and for a count of continuation codes
    /// past what a byte holds, which no JEDEC bank reaches.
    pub fn jedec(&self) -> Option<Jep106> {
        if self.vendor == 0 {
            return None;
        }
        let continuation = u8::try_from(self.vendor >> 7).ok()?;
        Some(Jep106 { continuation, identity: (self.vendor & 0x7f) as u8 })
    }
}

impl<T: Dmi> Dm<T> {
    /// Reads the selected hart's Machine Information CSRs. The hart must be halted.
    pub fn hart_identity(&mut self) -> Result<HartIdentity, DmError> {
        Ok(HartIdentity {
            vendor: self.read_csr(MVENDORID)?,
            architecture: self.read_csr(MARCHID)?,
            implementation: self.read_csr(MIMPID)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mvendorid_holds_the_continuation_codes_and_the_final_byte() {
        let example = HartIdentity { vendor: 0x60a, architecture: 0, implementation: 0 };
        assert_eq!(example.jedec(), Some(Jep106 { continuation: 12, identity: 0x0a }));
        let unimplemented = HartIdentity { vendor: 0, ..example };
        assert_eq!(unimplemented.jedec(), None);
        let past_any_bank = HartIdentity { vendor: 0x100 << 7, ..example };
        assert_eq!(past_any_bank.jedec(), None);
    }
}
