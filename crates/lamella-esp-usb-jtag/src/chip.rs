//! The Espressif chip behind a USB-Serial-JTAG controller, named from the probe alone.
//!
//! The TAPs of its JTAG chain say which chip it is. The chip's identity eFuses, read over the Debug
//! Module's system bus, give its MAC address and its revision, and the hart keeps running while they
//! are read. The controller's USB serial number is that same MAC address, so the two can be checked
//! against each other.

use lamella_riscv_debug::{AccessSize, Dm, DmError, Dmi};

/// The chips the tools name, each a row of the chip table every route reads: where its identity
/// eFuses are, where its hart starts, where its flash hangs from and which watchdogs it leaves
/// counting.
pub use lamella_esp_chip::{
    CHIPS, ChainTap, ESP32_C6, ESP32_P4, ESP32_S31, EspChip, RevisionField, Revisions, chip_by_chain, chip_by_chain_in,
};

/// What the probe alone says about a chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChipIdentity {
    /// The chip its JTAG chain names.
    pub chip: EspChip,
    /// The MAC address its eFuses hold, most significant byte first.
    pub mac: [u8; 6],
    /// The chip revision vM.X, as (M, X).
    pub revision: (u8, u8),
}

impl ChipIdentity {
    /// The MAC address in the form the controller gives as its USB serial number, such as
    /// `9C:CC:01:43:DD:C8`.
    pub fn mac_string(&self) -> String {
        self.mac.iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(":")
    }

    /// Whether `serial`, a controller's USB serial number, is this chip's MAC address.
    pub fn matches_serial(&self, serial: &str) -> bool {
        serial.eq_ignore_ascii_case(&self.mac_string())
    }
}

/// Names the chip whose JTAG chain reads `idcodes`, each TAP's IDCODE nearest TDO first
/// ([`chip_by_chain`]), and reads its identity eFuses over the system bus. The hart is not halted.
/// `Ok(None)` when this crate names no chip by that chain.
///
/// # Errors
/// [`DmError::NoSystemBus`] where the module has no system bus that takes words, and the bus's
/// errors.
pub fn identify<T: Dmi>(dm: &mut Dm<T>, idcodes: &[u32]) -> Result<Option<ChipIdentity>, DmError> {
    match chip_by_chain(idcodes) {
        Some(chip) => read_identity(dm, chip).map(Some),
        None => Ok(None),
    }
}

/// Reads `chip`'s identity eFuses over the system bus, without halting the hart.
///
/// # Errors
/// As [`identify`].
pub fn read_identity<T: Dmi>(dm: &mut Dm<T>, chip: &EspChip) -> Result<ChipIdentity, DmError> {
    let low = dm.read_bus(chip.mac_low, AccessSize::Word)?;
    let high = dm.read_bus(chip.mac_high, AccessSize::Word)?;
    let word = dm.read_bus(chip.revision.register, AccessSize::Word)?;
    Ok(ChipIdentity { chip: *chip, mac: chip.mac(low, high), revision: chip.revision.decode(word) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_riscv_debug::reg;
    use std::collections::BTreeMap;

    /// A Debug Module with a system bus that takes words, over a sparse memory; any other access
    /// fails the test.
    struct Bus {
        memory: BTreeMap<u32, u32>,
        sbcs: u32,
        address: u32,
        data: u32,
        reads: Vec<u32>,
    }

    impl Bus {
        fn new(words: &[(u32, u32)]) -> Self {
            Self { memory: words.iter().copied().collect(), sbcs: 0, address: 0, data: 0, reads: Vec::new() }
        }
    }

    impl Dmi for Bus {
        fn dmi_read(&mut self, addr: u8) -> Result<u32, DmError> {
            match addr {
                reg::SBCS => Ok((1 << 29) | (32 << 5) | (1 << 2)),
                reg::SBDATA0 => Ok(self.data),
                other => Err(DmError::Dmi(format!("read of DM register {other:#04x}"))),
            }
        }

        fn dmi_write(&mut self, addr: u8, data: u32) -> Result<(), DmError> {
            match addr {
                reg::SBCS => self.sbcs = data,
                reg::SBADDRESS0 => {
                    self.address = data;
                    if self.sbcs & (1 << 20) != 0 {
                        self.data = self.memory.get(&data).copied().unwrap_or(0);
                        self.reads.push(data);
                    }
                }
                other => return Err(DmError::Dmi(format!("write of DM register {other:#04x}"))),
            }
            Ok(())
        }
    }

    /// The C6's identity eFuses for MAC `9C:CC:01:43:DD:C8` and revision v0.1, every bit around the
    /// fields set.
    fn c6_fuses() -> Bus {
        Bus::new(&[(0x600B_0844, 0x0143_DDC8), (0x600B_0848, 0xABCD_9CCC), (0x600B_0850, 0xFF07_FFFF)])
    }

    #[test]
    fn the_c6_is_named_by_its_idcode_and_its_mac_and_revision_read_from_its_efuses() {
        let mut dm = Dm::new(c6_fuses());
        let identity = identify(&mut dm, &[0x0000_DC25]).unwrap().unwrap();
        assert_eq!(identity.chip.name, "ESP32-C6");
        assert_eq!(identity.mac, [0x9C, 0xCC, 0x01, 0x43, 0xDD, 0xC8]);
        assert_eq!(identity.mac_string(), "9C:CC:01:43:DD:C8");
        assert_eq!(identity.revision, (0, 1));
        assert!(identity.matches_serial("9c:cc:01:43:dd:c8"));
        assert!(!identity.matches_serial("9C:CC:01:44:8C:1C"));
        assert_eq!(dm.dmi_mut().reads, [0x600B_0844, 0x600B_0848, 0x600B_0850], "only the identity eFuses are read");
    }

    /// The ESP32-S31's identity eFuses for MAC `00:00:5E:00:53:31` and revision v1.3, every bit around
    /// the revision's fields set, and `0xFFFE` above the MAC's high 16 bits, as the part reads them.
    fn s31_fuses() -> Bus {
        Bus::new(&[(0x2071_5050, 0x5E00_5331), (0x2071_5054, 0xFFFE_0000), (0x2071_505C, 0xFF4F_FFFF)])
    }

    /// **THE ESP32-S31 IS NAMED BY ITS CHAIN OF TWO TAPS**, and its MAC address and revision are read
    /// from its own identity eFuses, and only those; its first TAP alone names nothing.
    #[test]
    fn the_s31_is_named_by_its_chain_and_its_mac_and_revision_read_from_its_efuses() {
        let mut dm = Dm::new(s31_fuses());
        let identity = identify(&mut dm, &[0x0000_3C25, 0x0002_0C25]).unwrap().expect("the S31's chain names it");
        assert_eq!(identity.chip.name, "ESP32-S31");
        assert_eq!(identity.mac_string(), "00:00:5E:00:53:31");
        assert_eq!(identity.revision, (1, 3));
        assert!(identity.matches_serial("00:00:5e:00:53:31"));
        assert_eq!(dm.dmi_mut().reads, [0x2071_5050, 0x2071_5054, 0x2071_505C], "only the identity eFuses are read");
        let mut first_only = Dm::new(s31_fuses());
        assert_eq!(identify(&mut first_only, &[0x0000_3C25]), Ok(None));
        assert!(first_only.dmi_mut().reads.is_empty());
    }

    /// **THE ESP32-P4 IS NAMED BY ITS CHAIN OF TWO TAPS OF ONE IDCODE**, and its MAC address and revision are
    /// read from its own identity eFuses, and only those, the revision's major number from its two fields.
    #[test]
    fn the_p4_is_named_by_its_chain_and_its_mac_and_revision_read_from_its_efuses() {
        let fuses = Bus::new(&[(0x5012_D044, 0x5E00_5304), (0x5012_D048, 0xFFFF_0000), (0x5012_D04C, 0xFF7F_FFF2)]);
        let mut dm = Dm::new(fuses);
        let identity = identify(&mut dm, &[0x0001_2C25, 0x0001_2C25]).unwrap().expect("the P4's chain names it");
        assert_eq!(identity.chip.name, "ESP32-P4");
        assert_eq!(identity.mac_string(), "00:00:5E:00:53:04");
        assert_eq!(identity.revision, (3, 2));
        assert_eq!(dm.dmi_mut().reads, [0x5012_D044, 0x5012_D048, 0x5012_D04C], "only the identity eFuses are read");
    }

    #[test]
    fn the_revision_reads_both_fields_at_their_widest() {
        let mut dm = Dm::new(Bus::new(&[(0x600B_0850, 0x00C0_0000 | (0xB << 18))]));
        assert_eq!(read_identity(&mut dm, &ESP32_C6).unwrap().revision, (3, 0xB));
    }

    #[test]
    fn an_idcode_no_chip_here_has_names_nothing_and_reads_nothing() {
        let mut dm = Dm::new(c6_fuses());
        assert_eq!(identify(&mut dm, &[0x0000_5C25]), Ok(None));
        assert!(dm.dmi_mut().reads.is_empty());
    }
}
