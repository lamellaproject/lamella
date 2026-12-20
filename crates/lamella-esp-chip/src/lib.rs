//! One row of facts per Espressif chip, read by everything that reaches the chip: its JTAG debug
//! stack, its flash route over JTAG and its flash route through the ROM's serial download protocol.
//!
//! A row says how the chip is named from its debug port alone (the TAPs of its JTAG chain, which
//! one reaches its harts, and the eFuses that hold its MAC address and its revision), where its hart
//! starts, which instruction set extensions its harts implement, where its SPI flash hangs from,
//! which watchdogs keep counting while its hart is halted, and the two respects in which its ROM's
//! serial protocol differs from another chip's. [`CHIPS`] holds every row; a route finds its chip
//! there and reads only that row.
//!
//! The facts that name a chip are in every row. The facts a route needs come in groups: what the
//! flash route over JTAG reaches the flash with, how the ROM boots an image, and how the ROM speaks
//! the serial download protocol. A row holds each group whole or not at all, and a route refuses a
//! chip whose row lacks a group it needs, naming what the table does not say.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

/// Espressif's USB vendor id, which the USB-Serial-JTAG controller enumerates with.
pub const ESPRESSIF_VID: u16 = 0x303A;

/// The USB-Serial-JTAG controller's product id: the same on every chip that has the controller, so
/// the product id names no chip. The device's serial number is the chip's MAC address.
pub const USB_SERIAL_JTAG_PID: u16 = 0x1001;

/// A chip's MAC address, most significant byte first: the address that names one chip, and that its
/// USB-Serial-JTAG controller gives as its USB serial number, six bytes in hexadecimal separated by
/// colons, `9C:CC:01:43:DD:C8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mac(pub [u8; 6]);

impl Mac {
    /// The address `serial` spells in the USB serial number's form, in either case, or `None` when it
    /// is not that form.
    #[must_use]
    pub fn from_usb_serial(serial: &str) -> Option<Mac> {
        let mut bytes = [0u8; 6];
        let mut fields = serial.split(':');
        for byte in &mut bytes {
            let field = fields.next()?;
            if field.len() != 2 || !field.bytes().all(|digit| digit.is_ascii_hexdigit()) {
                return None;
            }
            *byte = u8::from_str_radix(field, 16).ok()?;
        }
        fields.next().is_none().then_some(Mac(bytes))
    }

    /// The address as one number, its first byte the most significant.
    #[must_use]
    pub fn value(self) -> u64 {
        self.0.iter().fold(0, |value, byte| (value << 8) | u64::from(*byte))
    }
}

impl core::fmt::Display for Mac {
    /// The USB serial number's form, in upper case.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02X}:{b:02X}:{c:02X}:{d:02X}:{e:02X}:{g:02X}")
    }
}

/// A TAP of a chip's JTAG chain: the IDCODE it reads from reset, and how many bits its instruction
/// register holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainTap {
    /// The IDCODE.
    pub idcode: u32,
    /// The instruction register's length.
    pub ir_len: u8,
}

/// An Espressif chip the tools name: its JTAG chain, where its identity eFuses are, where its hart
/// starts, where its flash hangs from, which watchdogs it leaves counting, and how its ROM speaks the
/// serial protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EspChip {
    /// The chip's name, as its manual is titled.
    pub name: &'static str,
    /// The TAPs of the chip's JTAG chain, nearest TDO first, as a scan of the chain from reset reads
    /// them. A scan measures only their instruction registers' total, so each TAP's length is the
    /// row's, checked against what the chain captures.
    pub chain: &'static [ChainTap],
    /// Which TAP of [`chain`](Self::chain), counted from 0 nearest TDO, reaches the Debug Module of
    /// the harts the tools run programs on.
    pub debug_tap: u8,
    /// The address of the register holding the MAC address's low 32 bits.
    pub mac_low: u32,
    /// The address of the register holding the MAC address's high 16 bits, in its bits 15:0.
    pub mac_high: u32,
    /// Where the chip revision is.
    pub revision: RevisionField,
    /// Where the hart is halted after a reset with halt-on-reset requested: the first word of the
    /// boot ROM.
    pub reset_vector: u32,
    /// The instruction set extensions that the harts the tools run programs on implement beyond
    /// RV32IMAC.
    pub extensions: Extensions,
    /// The watchdogs that keep counting while the hart is halted.
    pub watchdogs: Watchdogs,
    /// What the flash route over JTAG reaches the chip's flash with: the flash's pins and the RAM
    /// its routines run in. `None` where the table does not hold them.
    pub flash: Option<JtagFlash>,
    /// Where and how the chip's ROM boots an image from its flash. `None` where the table does not
    /// hold it.
    pub boot: Option<Boot>,
    /// How the chip's ROM speaks the serial download protocol. `None` where the table does not hold
    /// it.
    pub rom_serial: Option<RomSerial>,
}

/// The instruction set extensions that a chip's harts implement beyond RV32IMAC: the RV32I base
/// with the M, A and C standard extensions, which every row's harts implement. A debugger's listing
/// of the chip's code reads the instructions of the extensions set here, and shows any instruction
/// of another extension as data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extensions {
    /// F, single-precision floating point.
    pub f: bool,
    /// Zcb: the compressed byte and halfword loads and stores, sign and zero extensions, `not` and
    /// `mul`.
    pub zcb: bool,
    /// Zcmp: the compressed pushes, pops and register pair moves.
    pub zcmp: bool,
    /// Zcmt: the table jumps.
    pub zcmt: bool,
    /// Zba: address generation.
    pub zba: bool,
    /// Zbb: basic bit manipulation.
    pub zbb: bool,
    /// Zbc: carry-less multiplication.
    pub zbc: bool,
    /// Zbs: single-bit instructions.
    pub zbs: bool,
}

/// What the flash route over JTAG reaches a chip's flash with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JtagFlash {
    /// The pins of the SPI flash outside the chip.
    pub pins: FlashPins,
    /// The RAM a host stages its flash routines in, beside a hart halted at its reset vector: the
    /// boot ROM has run no instruction then, so none of the chip's RAM is in use.
    pub routine_ram: Span,
}

impl EspChip {
    /// The MAC address the words read at [`mac_low`](Self::mac_low) and [`mac_high`](Self::mac_high)
    /// hold, most significant byte first, as the controller's USB serial number gives it. Only bits
    /// 15:0 of the high word are the MAC's.
    #[must_use]
    pub fn mac(&self, low: u32, high: u32) -> [u8; 6] {
        [(high >> 8) as u8, high as u8, (low >> 24) as u8, (low >> 16) as u8, (low >> 8) as u8, low as u8]
    }
}

impl RevisionField {
    /// The revision vM.X that `word`, read from [`register`](Self::register), holds, as (M, X).
    #[must_use]
    pub fn decode(&self, word: u32) -> (u8, u8) {
        let field = |(shift, width): (u8, u8)| ((word >> shift) & ((1 << width) - 1)) as u8;
        (field(self.major), field(self.minor))
    }
}

/// A span of the chip's address space: where it starts and how many bytes it covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    /// The first address.
    pub base: u32,
    /// How many bytes.
    pub len: u32,
}

impl Span {
    /// Whether `len` bytes from `address` lie wholly inside the span.
    #[must_use]
    pub fn holds(&self, address: u32, len: u32) -> bool {
        address >= self.base && u64::from(address) + u64::from(len) <= u64::from(self.base) + u64::from(self.len)
    }
}

/// Where and how a chip's ROM boots an image from its flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boot {
    /// The chip ID an image's extended header names. The ROM checks it before it runs the image.
    pub chip_id: u16,
    /// Where in the flash the ROM finds the image it boots.
    pub flash_offset: u32,
    /// The highest chip revision an image declares it runs on, as major * 100 + minor.
    pub max_revision_full: u16,
    /// Where the cache maps the flash into the address space.
    pub flash_window: Span,
    /// The RAM the ROM loads an image's segments into.
    pub sram: Span,
    /// The part of `sram` that an image the ROM loads may use: the RAM below the ROM's own stack and
    /// data, which the ROM keeps while it loads and starts the image. Every segment the ROM loads
    /// must lie in it.
    pub image_ram: Span,
    /// The ROM's direct boot, on a chip that has one.
    pub direct_boot: Option<DirectBoot>,
    /// A first stage, on a chip whose ROM has no direct boot: it starts a program in place
    /// from the flash, as a ROM's direct boot does. A row has a direct boot or a first stage, never
    /// both.
    pub first_stage: Option<FirstStage>,
    /// The ELF machine (`e_machine`) the chip's programs are built for.
    pub elf_machine: u16,
    /// The flash clocks an image's header can ask the ROM for, each with the code that asks for it.
    /// The codes differ from chip to chip, so each chip's come from its own edition of the "Firmware
    /// Image Format" document.
    pub flash_frequencies: &'static [FlashFrequency],
}

/// A flash clock an image's header can ask the ROM for, and the code that asks for it. The code goes
/// in the low four bits of the header's fourth byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashFrequency {
    /// The flash clock, in MHz.
    pub mhz: u8,
    /// The header's code for it.
    pub code: u8,
}

/// A ROM's direct boot: the flash's first two words select it, and the ROM maps the flash through
/// the cache and runs the program in place, loading nothing into RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectBoot {
    /// The word the flash's first two words both hold.
    pub magic: u32,
    /// Where the ROM enters the program: the first instruction after the two words, through the
    /// cache.
    pub entry: u32,
}

/// How a first stage starts a program in place on a chip whose ROM has no direct boot.
///
/// The ROM loads the first stage into RAM, as it loads any image. The first stage maps the whole
/// flash through the MMU, so that flash offset k reads at the window's base plus k, as a direct boot
/// maps it. It then checks that the program's first two words both hold `magic`, and jumps to the
/// instruction after them. So the program keeps the shape of a direct-boot program, moved to
/// `program_offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstStage {
    /// Where the program starts in the flash: `magic` twice, then its first instruction. This is a
    /// fact of the row and not of the first stage's code, so a later layout of the flash changes the
    /// row alone.
    pub program_offset: u32,
    /// Where the ROM loads the first stage, and where it starts it.
    pub load_address: u32,
    /// The word that the program's first two words both hold.
    pub magic: u32,
    /// The MMU that maps the flash into the window.
    pub mmu: FlashMmu,
    /// The cache controller's invalidate, which the first stage runs over the mapped window.
    pub invalidate: CacheInvalidate,
}

/// The MMU that maps pages of the flash into the window the cache reads through. It has one entry
/// for each page of the window, and an entry is read and written through two registers: the index
/// register selects the entry, and the content register then holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashMmu {
    /// The register that selects an entry.
    pub index: u32,
    /// The register that reads and writes the selected entry.
    pub content: u32,
    /// The register whose field gives the size of the MMU's pages.
    pub page_size_register: u32,
    /// Where the page-size field sits in that register: its lowest bit, and its width in bits.
    pub page_size_field: (u8, u8),
    /// The field's value for pages of `page_size` bytes.
    pub page_size_code: u32,
    /// The page size the first stage's map is written for, in bytes.
    pub page_size: u32,
    /// How many entries the MMU has.
    pub entries: u32,
    /// The bit that marks an entry valid. The bits below it hold the number of the flash page that
    /// the entry maps.
    pub valid: u32,
}

/// The cache controller's invalidate over a span of the window. The caches to invalidate, the span's
/// address and its size each go in their own register; setting `start` in the control register then
/// starts the invalidate, and the controller clears `start` and sets `done` when it has finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheInvalidate {
    /// The control register.
    pub control: u32,
    /// The register that names the caches to invalidate.
    pub map: u32,
    /// The register that holds the span's address.
    pub address: u32,
    /// The register that holds the span's size, in bytes.
    pub size: u32,
    /// The value for `map` that names every cache that can hold the flash's bytes.
    pub every_cache: u32,
    /// The control register's bit that starts an invalidate.
    pub start: u32,
    /// The control register's bit that says the invalidate is done.
    pub done: u32,
}

/// Where a chip keeps its revision vM.X: one register, and the major number M and the minor
/// number X as bit fields of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevisionField {
    /// The register's address.
    pub register: u32,
    /// The major number's lowest bit and its width.
    pub major: (u8, u8),
    /// The minor number's lowest bit and its width.
    pub minor: (u8, u8),
}

/// Where a chip's flash hangs from: its IO MUX and GPIO matrix, how they lay out a pin's registers,
/// and the GPIO number of each flash signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashPins {
    /// The IO MUX's base address.
    pub io_mux: u32,
    /// The GPIO matrix's base address.
    pub gpio: u32,
    /// Where the IO MUX and the GPIO matrix keep each pin's registers.
    pub layout: PinLayout,
    /// Chip select, active low.
    pub cs: u8,
    /// The flash's data output, which the chip reads.
    pub q: u8,
    /// Write protect, active low.
    pub wp: u8,
    /// Hold, active low.
    pub hd: u8,
    /// The clock.
    pub clk: u8,
    /// The flash's data input, which the chip drives.
    pub d: u8,
}

impl FlashPins {
    /// The six pins in the order a saved pin state keeps them: chip select, data out, write
    /// protect, hold, clock, data in.
    #[must_use]
    pub fn all(&self) -> [u8; 6] {
        [self.cs, self.q, self.wp, self.hd, self.clk, self.d]
    }

    /// The pins the chip drives: all but the flash's data output.
    #[must_use]
    pub fn outputs(&self) -> [u8; 5] {
        [self.cs, self.wp, self.hd, self.clk, self.d]
    }

    /// The address of `pin`'s IO MUX register, `IO_MUX_GPIOn_REG`.
    #[must_use]
    pub fn io_mux_register(&self, pin: u8) -> u32 {
        self.io_mux + self.layout.io_mux_first + 4 * u32::from(pin)
    }

    /// The address of `pin`'s output selection register, `GPIO_FUNCn_OUT_SEL_CFG_REG`.
    #[must_use]
    pub fn out_sel_register(&self, pin: u8) -> u32 {
        self.gpio + self.layout.out_sel_first + 4 * u32::from(pin)
    }

    /// `pin`'s bit in the GPIO matrix's registers for its group of pins, or `None` for a pin past the
    /// groups the layout holds.
    #[must_use]
    pub fn bit(&self, pin: u8) -> Option<PinBit> {
        let group = self.layout.groups.get(usize::from(pin / 32))?;
        Some(PinBit {
            out: self.gpio + group.out,
            enable: self.gpio + group.enable,
            input: self.gpio + group.input,
            bit: pin % 32,
        })
    }

    /// The first of the six pins, in [`all`](Self::all)'s order, that lies past the groups the
    /// layout holds, if any: a row whose pins the GPIO matrix's registers do not reach.
    #[must_use]
    pub fn pin_past_groups(&self) -> Option<u8> {
        self.all().into_iter().find(|pin| self.bit(*pin).is_none())
    }
}

/// Where a chip's IO MUX and GPIO matrix keep the registers that switch a pin to GPIO and drive it.
///
/// Each pin has a register in the IO MUX and an output selection register in the GPIO matrix, each 4
/// bytes after the previous pin's. The GPIO matrix keeps the pins' output values, output enables and
/// input levels a bit a pin, in one register of each for every group of 32 pins. Each output and
/// output enable register has a set register 4 bytes after it and a clear register 8 bytes after
/// it, which change only the bits written as 1.
///
/// Every chip in the table has the same IO MUX fields at the same bits: the function in bits 14:12,
/// where function 1 is the GPIO, and the input enable in bit 9.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinLayout {
    /// GPIO0's `IO_MUX_GPIOn_REG`, in bytes from the IO MUX's base.
    pub io_mux_first: u32,
    /// GPIO0's `GPIO_FUNCn_OUT_SEL_CFG_REG`, in bytes from the GPIO matrix's base.
    pub out_sel_first: u32,
    /// The output selection that drives a pin from its bits of the output and output enable
    /// registers: the simple GPIO output.
    pub simple_output: u32,
    /// The output selection register's bit, as a mask, that takes the pin's output enable from its
    /// bit of the output enable register.
    pub enable_select: u32,
    /// The registers of each group of 32 pins, GPIO0 to GPIO31 first.
    pub groups: &'static [PinGroup],
}

/// The GPIO matrix's registers for one group of 32 pins, in bytes from its base. In the k-th group,
/// bit n of each is GPIO 32k + n.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinGroup {
    /// The output values.
    pub out: u32,
    /// The output enables.
    pub enable: u32,
    /// The input levels.
    pub input: u32,
}

/// One pin's bit in the GPIO matrix's registers for its group, at their addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinBit {
    /// The output register's address.
    pub out: u32,
    /// The output enable register's address.
    pub enable: u32,
    /// The input register's address.
    pub input: u32,
    /// The pin's bit in each of them, 0 the least significant.
    pub bit: u8,
}

impl PinBit {
    /// The bit as a mask of its registers' words.
    #[must_use]
    pub const fn mask(&self) -> u32 {
        1 << self.bit
    }

    /// The register that sets the output bits written as 1.
    #[must_use]
    pub const fn out_set(&self) -> u32 {
        self.out + 4
    }

    /// The register that clears the output bits written as 1.
    #[must_use]
    pub const fn out_clear(&self) -> u32 {
        self.out + 8
    }

    /// The register that sets the output enable bits written as 1.
    #[must_use]
    pub const fn enable_set(&self) -> u32 {
        self.enable + 4
    }

    /// The register that clears the output enable bits written as 1.
    #[must_use]
    pub const fn enable_clear(&self) -> u32 {
        self.enable + 8
    }
}

/// Where a chip's watchdogs are: the main system watchdog of each timer group, and the RTC watchdog
/// with the super watchdog beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watchdogs {
    /// The timer groups, each with its main system watchdog.
    pub timer_groups: [TimerGroup; 2],
    /// The RTC watchdog's base address, with the super watchdog's registers.
    pub rtc: u32,
}

/// A timer group: where its registers are, and the three bits of the chip's clock and reset
/// controller that clock its registers, hold it in reset, and clock its main system watchdog.
///
/// The watchdog's clock is apart from the registers' clock. So a group whose registers do not answer
/// may still have a watchdog that counts, and only the watchdog's clock off, or the group held in
/// reset, shows that it cannot count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerGroup {
    /// The group's base address.
    pub base: u32,
    /// The bit that clocks the group's registers. While it is clear they do not answer, so a hold that
    /// must reach the watchdog sets it first, and clears it again once it puts the watchdog back.
    pub registers_clock: RegisterBit,
    /// The bit that holds the group in reset while it is set.
    pub reset: RegisterBit,
    /// The bit that clocks the group's main system watchdog.
    pub watchdog_clock: RegisterBit,
}

/// One bit of a register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterBit {
    /// The register's address.
    pub register: u32,
    /// The bit's number, 0 the least significant.
    pub bit: u8,
}

impl RegisterBit {
    /// The bit as a mask of its register's word.
    #[must_use]
    pub const fn mask(&self) -> u32 {
        1 << self.bit
    }

    /// Whether the bit is set in `word`, read from [`register`](Self::register).
    #[must_use]
    pub const fn is_set(&self, word: u32) -> bool {
        word & self.mask() != 0
    }
}

/// How a chip's ROM speaks the serial download protocol, in the two respects that differ between
/// chips.
///
/// **Guessing either wrong does not fail cleanly.** A wrong status length mis-slices every
/// response that carries a payload, and a flash-write declaration with the wrong number of argument
/// words is refused as an invalid message, which says nothing about argument counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RomSerial {
    /// How many status bytes end each of the ROM's responses: four (status, error and two reserved
    /// bytes) or two (status and error).
    pub status_bytes: u8,
    /// Whether the command that opens a flash write takes a fifth argument word.
    pub flash_begin_takes_fifth_word: bool,
}

/// The ESP32-C6.
///
/// Its manual (ESP32-C6 Technical Reference Manual, version 1.2) places the eFuse controller at
/// `0x600B_0800` (Table 5.3-2), with `EFUSE_RD_MAC_SPI_SYS_0_REG` at `0x0044` holding the MAC
/// address's low 32 bits and `EFUSE_RD_MAC_SPI_SYS_1_REG` at `0x0048` its high 16 bits (section 6.4,
/// Registers 6.18 and 6.19). The ESP32-C6 Series SoC Errata (version 1.3), section 1.2, Table 1.1,
/// places the revision in `EFUSE_RD_MAC_SPI_SYS_3_REG` (`0x0050`): M in bits 23:22, X in bits 21:18.
/// The manual does not describe the chip's JTAG chain: it is one TAP, whose IDCODE and 5-bit
/// instruction register here are what the TAP reads. Its ROM starts at `0x4000_0000` (Table 5.3-1),
/// where the hart halts after a reset. Its HP hart implements RV32IMAC and no other extension (the
/// ESP32-C6 Series Datasheet, version 1.5, section 4.1.1.1).
///
/// Its watchdogs are [`ESP32_C6_WATCHDOGS`], and the flash route over JTAG reaches its flash with
/// [`ESP32_C6_JTAG_FLASH`]. Its ROM answers with the four-byte status form, which a verification
/// reply shows as a 32-character digest followed by four status bytes in a 36-byte body, and its
/// flash-write declaration takes the fifth argument word: four are refused.
pub const ESP32_C6: EspChip = EspChip {
    name: "ESP32-C6",
    chain: &[ChainTap { idcode: 0x0000_DC25, ir_len: 5 }],
    debug_tap: 0,
    mac_low: 0x600B_0844,
    mac_high: 0x600B_0848,
    revision: RevisionField { register: 0x600B_0850, major: (22, 2), minor: (18, 4) },
    reset_vector: 0x4000_0000,
    extensions: Extensions {
        f: false,
        zcb: false,
        zcmp: false,
        zcmt: false,
        zba: false,
        zbb: false,
        zbc: false,
        zbs: false,
    },
    watchdogs: ESP32_C6_WATCHDOGS,
    flash: Some(ESP32_C6_JTAG_FLASH),
    boot: Some(ESP32_C6_BOOT),
    rom_serial: Some(RomSerial { status_bytes: 4, flash_begin_takes_fifth_word: true }),
};

/// What the flash route over JTAG reaches the ESP32-C6's flash with: its flash pins
/// ([`ESP32_C6_FLASH_PINS`]), and 64 KiB of its HP SRAM from `0x4086_0000` for the routines.
pub const ESP32_C6_JTAG_FLASH: JtagFlash = JtagFlash {
    pins: ESP32_C6_FLASH_PINS,
    routine_ram: Span { base: 0x4086_0000, len: 0x1_0000 },
};

/// How the ESP32-C6's ROM boots from its flash.
///
/// The image is at offset 0 of the flash, the offset the "Firmware Image Format" document's
/// ESP32-C6 edition gives the image the ROM boots. Its chip ID is 13: the ROM runs an image naming
/// 13 and stops in the ROM on one naming another chip. An image declares revisions up to v0.99,
/// which covers every revision the chip's errata lists (v0.0 to v0.2, ESP32-C6 Series SoC Errata,
/// version 1.3, Table 1.1).
///
/// The cache maps the flash at `0x4200_0000`, through a 16 MB window (the manual, section
/// 5.3.3.1); the HP SRAM is 512 KB from `0x4080_0000` (Table 5.3-1). Direct boot (section 9.2.2)
/// is selected by `0xAEDB_041D` in the flash's first two words; the ROM then maps the whole flash
/// linearly through the window and enters the program at `0x4200_0008`. The chip is a RISC-V
/// part (ELF machine 243).
///
/// An image's header asks for the flash clock with code 0 for 80 MHz and for 40 MHz, because which
/// of the two code 0 gives depends on the clock source of the memory SPI, and with code 2 for 20 MHz
/// (the "Firmware Image Format" document's ESP32-C6 edition).
///
/// While the ROM loads and starts an image, it keeps its own stack and data at the top of the HP
/// SRAM, from `0x4087_C610`. So an image the ROM loads may use the HP SRAM below that address.
pub const ESP32_C6_BOOT: Boot = Boot {
    chip_id: 13,
    flash_offset: 0,
    max_revision_full: 99,
    flash_window: Span { base: 0x4200_0000, len: 0x0100_0000 },
    sram: Span { base: 0x4080_0000, len: 0x0008_0000 },
    image_ram: Span { base: 0x4080_0000, len: 0x0007_C610 },
    direct_boot: Some(DirectBoot { magic: 0xAEDB_041D, entry: 0x4200_0008 }),
    first_stage: None,
    elf_machine: 243,
    flash_frequencies: &[
        FlashFrequency { mhz: 80, code: 0 },
        FlashFrequency { mhz: 40, code: 0 },
        FlashFrequency { mhz: 20, code: 2 },
    ],
};

/// The flash pins of the ESP32-C6, from its manual's Table 7.12-1, where function 1 of each is the
/// GPIO: SPICS0 is GPIO24, SPIQ GPIO25, SPIWP GPIO26, SPIHD GPIO28, SPICLK GPIO29 and SPID GPIO30.
/// The IO MUX is at `0x6009_0000` and the GPIO matrix at `0x6009_1000` (Table 5.3-2), their
/// registers as [`ESP32_C6_PIN_LAYOUT`] places them.
pub const ESP32_C6_FLASH_PINS: FlashPins = FlashPins {
    io_mux: 0x6009_0000,
    gpio: 0x6009_1000,
    layout: ESP32_C6_PIN_LAYOUT,
    cs: 24,
    q: 25,
    wp: 26,
    hd: 28,
    clk: 29,
    d: 30,
};

/// Where the ESP32-C6 keeps a pin's registers, from its manual's chapter 7:
/// - `IO_MUX_GPIOn_REG` at `0x0004 + 4n` from the IO MUX (Register 7.20);
/// - `GPIO_FUNCn_OUT_SEL_CFG_REG` at `0x0554 + 4n` from the GPIO matrix (Register 7.16), where
///   `GPIO_FUNCn_OUT_SEL`, bits 7:0, selects the simple GPIO output with 128 (section 7.5.3), and
///   `GPIO_FUNCn_OEN_SEL`, bit 9, takes the output enable from bit n of `GPIO_ENABLE_REG`;
/// - one group of pins, which holds every GPIO of the chip: `GPIO_OUT_REG` at `0x0004`,
///   `GPIO_ENABLE_REG` at `0x0020` and `GPIO_IN_REG` at `0x003C`, with the set and clear registers
///   of the first two after each (Registers 7.1 to 7.6 and 7.8).
pub const ESP32_C6_PIN_LAYOUT: PinLayout = PinLayout {
    io_mux_first: 0x0004,
    out_sel_first: 0x0554,
    simple_output: 0x80,
    enable_select: 1 << 9,
    groups: &[PinGroup { out: 0x0004, enable: 0x0020, input: 0x003C }],
};

/// The ESP32-C6's watchdogs: timer group 0 at `0x6000_8000`, timer group 1 at `0x6000_9000`, and
/// the RTC watchdog at `0x600B_1C00` (Table 5.3-2).
///
/// Each group's clock and reset bits are in the PCR registers, from `0x6009_6000` (Table 5.3-2).
/// `PCR_TIMERGROUPn_CONF_REG` holds the registers' clock, `PCR_TGn_CLK_EN` in bit 0, and the reset,
/// `PCR_TGn_RST_EN` in bit 1. `PCR_TIMERGROUPn_WDT_CLK_CONF_REG` holds the watchdog's clock,
/// `PCR_TGn_WDT_CLK_EN` in bit 22. They are Registers 8.14 and 8.16 for timer group 0, and 8.17 and
/// 8.19 for timer group 1.
pub const ESP32_C6_WATCHDOGS: Watchdogs = Watchdogs {
    timer_groups: [
        TimerGroup {
            base: 0x6000_8000,
            registers_clock: RegisterBit { register: 0x6009_603C, bit: 0 },
            reset: RegisterBit { register: 0x6009_603C, bit: 1 },
            watchdog_clock: RegisterBit { register: 0x6009_6044, bit: 22 },
        },
        TimerGroup {
            base: 0x6000_9000,
            registers_clock: RegisterBit { register: 0x6009_6048, bit: 0 },
            reset: RegisterBit { register: 0x6009_6048, bit: 1 },
            watchdog_clock: RegisterBit { register: 0x6009_6050, bit: 22 },
        },
    ],
    rtc: 0x600B_1C00,
};

/// The ESP32-S31.
///
/// Its manual (ESP32-S31 Technical Reference Manual, pre-release version 0.2) places the eFuse
/// controller at `0x2071_5000` (Table 5.3-2) and does not publish its registers. The MAC address's
/// low 32 bits are in the word at `0x0050` and its high 16 bits in bits 15:0 of the word at `0x0054`,
/// where the part reads the address its controller gives as its USB serial number. The ESP32-S31
/// Series SoC Errata (version 0.2), section 1.2, Table 1.1, places the revision in
/// `EFUSE_RD_MAC_SYS3_REG`, the word at `0x005C`: M in bits 23:22, X in bits 21:18. The manual does
/// not describe the chip's JTAG chain: it is two TAPs, whose IDCODEs and 5-bit instruction registers
/// here are what the chain reads, and the Debug Module of the chip's HP harts is behind the second,
/// the one nearer TDI. Its ROM starts at `0x2F80_0000` (Table 5.3-1), where the hart halts after a
/// reset.
///
/// Its HP harts implement RV32IMAFC with the code size reduction extensions Zcb, Zcmp and Zcmt (the
/// ESP32-S31 Series Datasheet, pre-release version 0.6, section 4.1.1.1). The datasheet also names
/// "Zb extensions" without saying which. The row gives Zba, Zbb and Zbs, which together are the B
/// extension that the hart's `misa` register reports, and not Zbc, which B does not include.
/// Espressif's own extensions, XespV and XespLoop, use custom opcodes, which a listing shows as data.
///
/// Its watchdogs are [`ESP32_S31_WATCHDOGS`], the flash route over JTAG reaches its flash as
/// [`ESP32_S31_JTAG_FLASH`] gives it, and its ROM boots an image as [`ESP32_S31_BOOT`] says. Its ROM
/// ends every answer with four status bytes, as the ESP32-C6's does, and accepts a flash write's
/// declaration with the fifth argument word that Espressif's serial protocol document gives for
/// this chip.
pub const ESP32_S31: EspChip = EspChip {
    name: "ESP32-S31",
    chain: &[ChainTap { idcode: 0x0000_3C25, ir_len: 5 }, ChainTap { idcode: 0x0002_0C25, ir_len: 5 }],
    debug_tap: 1,
    mac_low: 0x2071_5050,
    mac_high: 0x2071_5054,
    revision: RevisionField { register: 0x2071_505C, major: (22, 2), minor: (18, 4) },
    reset_vector: 0x2F80_0000,
    extensions: Extensions {
        f: true,
        zcb: true,
        zcmp: true,
        zcmt: true,
        zba: true,
        zbb: true,
        zbc: false,
        zbs: true,
    },
    watchdogs: ESP32_S31_WATCHDOGS,
    flash: Some(ESP32_S31_JTAG_FLASH),
    boot: Some(ESP32_S31_BOOT),
    rom_serial: Some(RomSerial { status_bytes: 4, flash_begin_takes_fifth_word: true }),
};

/// How the ESP32-S31's ROM boots from its flash.
///
/// The image is at offset `0x2000` of the flash, the offset the "Firmware Image Format" document's
/// ESP32-S31 edition gives the image the ROM boots. Its chip ID is 32: the ROM runs an image naming 32
/// and stops in the ROM on one naming another chip. An image declares revisions up to v0.99, which
/// covers v0.0, the only revision the chip's errata lists (ESP32-S31 Series SoC Errata, version 0.2,
/// Table 1.1).
///
/// The cache maps the flash at `0x4000_0000`, through a window of 256 MB (the manual, section
/// 5.3.3.1); the HP SRAM is 512 KB from `0x2F00_0000` (Table 5.3-1). The ROM has no direct boot,
/// although the manual's section 6.2.2 describes one: it treats the two words that would select direct
/// boot as an image header that is not valid, and stops in the ROM. So it boots only an image it loads
/// into RAM, and a program runs in place from the flash through a first stage
/// ([`ESP32_S31_FIRST_STAGE`]), an image the ROM loads. The chip is a RISC-V part (ELF machine 243).
///
/// An image's header asks for the flash clock with code `0xF` for 80 MHz, 0 for 40 MHz and 2 for
/// 20 MHz (the "Firmware Image Format" document's ESP32-S31 edition).
///
/// While the ROM loads and starts an image, it keeps its own stack and data at the top of the HP
/// SRAM, from `0x2F07_AFB0`. So an image the ROM loads may use the HP SRAM below that address.
pub const ESP32_S31_BOOT: Boot = Boot {
    chip_id: 32,
    flash_offset: 0x2000,
    max_revision_full: 99,
    flash_window: Span { base: 0x4000_0000, len: 0x1000_0000 },
    sram: Span { base: 0x2F00_0000, len: 0x0008_0000 },
    image_ram: Span { base: 0x2F00_0000, len: 0x0007_AFB0 },
    direct_boot: None,
    first_stage: Some(ESP32_S31_FIRST_STAGE),
    elf_machine: 243,
    flash_frequencies: &[
        FlashFrequency { mhz: 80, code: 0xF },
        FlashFrequency { mhz: 40, code: 0 },
        FlashFrequency { mhz: 20, code: 2 },
    ],
};

/// The ESP32-S31's first stage: how a program runs in place from the chip's flash, because the
/// chip's ROM has no direct boot.
///
/// The program starts at flash offset `0x3000`, the sector after the first stage's own, and its
/// first two words hold `0xAEDB_041D`, as a direct-boot program's do on the ESP32-C6. The ROM loads
/// the first stage at `0x2F06_A2B0`.
///
/// The MMU belongs to the Flash MSPI controller at `0x2050_0000` (the manual's Table 5.3-2). Its
/// index, content and page-size registers are at `0x2050_0380`, `0x2050_037C` and `0x2050_0384`. The
/// ROM leaves its pages at 64 KiB, which is code 2 in bits 4:3 of the page-size register. It has 1024
/// entries, and bit 12 of an entry marks it valid, above the number of the flash page it maps.
///
/// The cache controller is at `0x2C00_0000` (Table 5.3-2). Its invalidate takes the caches to
/// invalidate in `0x2C00_00A0`, the address in `0x2C00_00A4` and the size in `0x2C00_00A8`. It starts
/// when bit 0 of `0x2C00_009C` is set, and the controller sets bit 4 there when it is done. The value
/// `0x13` names bits 0, 1 and 4, and bit 4 is the one the ROM's own last invalidate names.
pub const ESP32_S31_FIRST_STAGE: FirstStage = FirstStage {
    program_offset: 0x3000,
    load_address: 0x2F06_A2B0,
    magic: 0xAEDB_041D,
    mmu: FlashMmu {
        index: 0x2050_0380,
        content: 0x2050_037C,
        page_size_register: 0x2050_0384,
        page_size_field: (3, 2),
        page_size_code: 2,
        page_size: 0x1_0000,
        entries: 1024,
        valid: 1 << 12,
    },
    invalidate: CacheInvalidate {
        control: 0x2C00_009C,
        map: 0x2C00_00A0,
        address: 0x2C00_00A4,
        size: 0x2C00_00A8,
        every_cache: 0x13,
        start: 1,
        done: 1 << 4,
    },
};

/// What the flash route over JTAG reaches the ESP32-S31's flash with: its flash pins
/// ([`ESP32_S31_FLASH_PINS`]), and 64 KiB of its HP SRAM from `0x2F06_0000` for the routines.
pub const ESP32_S31_JTAG_FLASH: JtagFlash = JtagFlash {
    pins: ESP32_S31_FLASH_PINS,
    routine_ram: Span { base: 0x2F06_0000, len: 0x1_0000 },
};

/// The flash pins of the ESP32-S31, from its datasheet's Table 2-3, where function 1 of each is the
/// GPIO: chip select GPIO26, data out GPIO27, write protect GPIO28, hold GPIO30, the clock GPIO31 and
/// data in GPIO32. The IO MUX is at `0x2058_2000` and the GPIO matrix at `0x2058_3000` (the manual's
/// Table 5.3-2), their registers as [`ESP32_S31_PIN_LAYOUT`] places them. GPIO29, the `VDD_SPI` pad,
/// is not among them.
pub const ESP32_S31_FLASH_PINS: FlashPins = FlashPins {
    io_mux: 0x2058_2000,
    gpio: 0x2058_3000,
    layout: ESP32_S31_PIN_LAYOUT,
    cs: 26,
    q: 27,
    wp: 28,
    hd: 30,
    clk: 31,
    d: 32,
};

/// Where the ESP32-S31 keeps a pin's registers: its IO MUX register at the base + 4n, and its output
/// selection register at `0x0AF4 + 4n`, which selects the simple GPIO output with 256 and takes the
/// output enable from the enable register with bit 10. The pins come in groups of 32, whose output,
/// output enable and input registers are at `0x0004`, `0x0034` and `0x0064` for the first group, and
/// `0x0010`, `0x0040` and `0x0068` for the second.
pub const ESP32_S31_PIN_LAYOUT: PinLayout = PinLayout {
    io_mux_first: 0,
    out_sel_first: 0x0AF4,
    simple_output: 0x100,
    enable_select: 1 << 10,
    groups: &[
        PinGroup { out: 0x0004, enable: 0x0034, input: 0x0064 },
        PinGroup { out: 0x0010, enable: 0x0040, input: 0x0068 },
    ],
};

/// The ESP32-S31's watchdogs: timer group 0 at `0x2058_0000`, timer group 1 at `0x2058_1000`, and
/// the RTC watchdog at `0x2080_1000`, the block Table 5.3-2 calls the LP watchdog timer. Their
/// registers are at the ESP32-C6's offsets from those bases, with the same bits and keys: Registers
/// 7.10, 7.16 and 7.17 for a timer group's watchdog, and 8.1 and 8.6 to 8.9 for the RTC watchdog and
/// the super watchdog.
///
/// Each group's clock and reset bits are in one control word in the HP clock and reset block, from
/// `0x2058_7000` (Table 5.3-2): the word at `0x0114` for timer group 0 and the one at `0x011C` for
/// timer group 1, the registers' clock in bit 0, the reset in bit 1 and the watchdog's clock in bit
/// 11. The manual names that word, `HP_SYS_CLKRST_TIMERGRPn_CTRL0_REG` (section 7.4.1), and the
/// reset's field, `HP_SYS_CLKRST_TIMERGRPn_RST_EN` (section 7.4.6), but not their places. Section
/// 8.2.2.1 names the watchdog clock's field, `HP_SYS_CLKRST_TIMERGRP0_WDT_CLK_EN`, in a register it
/// calls `HP_SYS_CLKRST_PERI_CLK_CTRL20_REG`, without its place either. With bit 0 of its word set, a
/// group's registers answer at its base.
pub const ESP32_S31_WATCHDOGS: Watchdogs = Watchdogs {
    timer_groups: [
        TimerGroup {
            base: 0x2058_0000,
            registers_clock: RegisterBit { register: 0x2058_7114, bit: 0 },
            reset: RegisterBit { register: 0x2058_7114, bit: 1 },
            watchdog_clock: RegisterBit { register: 0x2058_7114, bit: 11 },
        },
        TimerGroup {
            base: 0x2058_1000,
            registers_clock: RegisterBit { register: 0x2058_711C, bit: 0 },
            reset: RegisterBit { register: 0x2058_711C, bit: 1 },
            watchdog_clock: RegisterBit { register: 0x2058_711C, bit: 11 },
        },
    ],
    rtc: 0x2080_1000,
};

/// Every chip the tools name, each by its JTAG chain.
pub const CHIPS: &[EspChip] = &[ESP32_C6, ESP32_S31];

/// The chip whose JTAG chain reads `idcodes`, each TAP's IDCODE nearest TDO first, if the tools
/// name it ([`chip_by_chain_in`] over [`CHIPS`]).
#[must_use]
pub fn chip_by_chain(idcodes: &[u32]) -> Option<&'static EspChip> {
    chip_by_chain_in(CHIPS, idcodes)
}

/// The chip among `chips` whose JTAG chain reads `idcodes`: the whole chain, every TAP in its place.
/// A chain with a TAP more or fewer, or its TAPs in another order, is no row's.
#[must_use]
pub fn chip_by_chain_in<'a>(chips: &'a [EspChip], idcodes: &[u32]) -> Option<&'a EspChip> {
    chips.iter().find(|chip| {
        chip.chain.len() == idcodes.len() && chip.chain.iter().zip(idcodes).all(|(tap, &idcode)| tap.idcode == idcode)
    })
}

#[cfg(test)]
mod tests;
