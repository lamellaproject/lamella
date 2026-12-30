//! Which mechanism writes which board, and the backends that drive them.

pub mod artifact;
pub mod backends;
pub mod behind_probe;
pub mod bootsel;
mod bootsel_regions;
pub mod contracts;
pub mod dfu;
pub mod esp;
pub mod external;
pub mod identity;
pub mod manifest;
pub mod picoboot;
pub mod placement;
pub mod region;
pub mod settings;
pub mod user_row;

use lamella_catalog as catalog;

/// How a board takes an image, and what the ahead-of-time backend calls its chip.
///
/// **HOW A BOARD IS PROGRAMMED IS NOT WHAT ITS `[[carriers]]` DECLARES, AND THE TWO READ ALIKE.**
/// A carrier records the path the Lamella Link console takes through a RUNNING board; this table
/// records how firmware reaches a BLANK one. A bridge usually offers both, which is why one is so
/// easily mistaken for the other.
///
/// The table lives here in ONE place with a census over it, so a board missing from it fails
/// loudly rather than quietly.
pub struct Programming {
    /// The board id, as `lamella boards` lists it.
    pub board: &'static str,
    /// What the ahead-of-time backend calls this chip, where it can build for it at all.
    ///
    /// **`None` MEANS FLASHABLE BUT NOT BUILDABLE, AND THAT IS A REAL STATE RATHER THAN A GAP IN
    /// THE TABLE.** `flash` takes an image that ALREADY EXISTS -- a published firmware, a release
    /// artifact, something another toolchain linked -- and needs no compiler to write it. `deploy`
    /// compiles first and therefore does need one. A board somebody else's toolchain can build for
    /// and ours cannot is exactly the case the `flash` verb was separated out to serve, so the
    /// table has to be able to say it.
    ///
    pub aot_target: Option<&'static str>,
    /// The route this board takes when nobody asks for another: its own mechanism.
    pub programmer: Programmer,
    /// The board's second route, where it has one: the route `--via probe` selects when this is a
    /// probe route, and `--via serial-port` when it is a chip ROM's route over a serial port
    /// ([`route_for`]). Naming a probe with `--probe <serial-number>` selects it too, where this is a
    /// probe route ([`route_for_request`]).
    ///
    /// **THE DEFAULT IS WHATEVER NEEDS NO HARDWARE THE OWNER DOES NOT ALREADY HAVE**, which is one
    /// rule covering every board rather than a preference stated per family:
    ///
    /// - a micro:bit has a DAPLink soldered to it, so its default is that probe
    /// - a NUCLEO has an ST-LINK soldered to it, so its default would be that
    /// - a Pico has no debug hardware at all, so its default is the bootloader drive
    /// - an ESP32-C6 board's USB connector reaches the chip's own USB-Serial-JTAG controller, which
    ///   carries both of its routes, so neither needs more than a cable, and the default is the one
    ///   that reads every byte back: the chip's own JTAG
    ///
    /// An external probe is therefore never a default anywhere -- not because probes are worse
    /// (the Pico's probe route is the only one that can verify) but because reaching for hardware
    /// the owner may not have turns "does this tool work" into "buy something first".
    ///
    /// Where this is `None` the board has exactly one route and `--via` is refused by name rather
    /// than ignored.
    pub alternate: Option<Programmer>,
}
/// The ways an image reaches a board. One variant per mechanism, not per board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Programmer {
    /// The micro:bit v1's on-board DAPLink probe, over SWD.
    MicrobitV1Daplink,
    /// The micro:bit v2's on-board DAPLink probe, over SWD. A separate variant from the v1's
    /// because the part differs: the write path checks the debug port's IDCODE BEFORE it erases,
    /// so pointing a v2 image at a v1 board stops at a message rather than erasing the board and
    /// then writing an image its core cannot run.
    MicrobitV2Daplink,
    /// A UF2 bootloader volume: the image is COPIED to a drive the halted chip presents. Needs no
    /// probe at all, which is why it is the shortest path from nothing to a running board -- and
    /// why it is the one a person with a brand-new board can follow.
    Uf2Volume {
        /// The chip family the bootloader checks the image against, so one built for another part
        /// is refused instead of run.
        family: u32,
        /// Where the image belongs in the chip's address space.
        base: u32,
    },
    /// An RP2350 over a general-purpose SWD probe, by the chip's own bootrom flash API.
    ///
    /// **NEVER A DEFAULT AND ALWAYS ASKED FOR.** A person who owns no probe has to be able to
    /// flash these boards, so the volume stays the route a board takes when nobody says otherwise.
    /// This is what `--via probe` selects, and what naming a probe with `--probe <serial-number>` selects,
    /// and it offers the one thing the volume cannot: every byte read back and compared.
    Rp2350Probe {
        /// Where the image belongs in the chip's address space.
        base: u32,
        /// Whether the board's flash device takes the 64 KiB block erase (D8h), so the write erases
        /// each whole block it covers with one command
        /// ([`lamella_cmsis_dap_rp2350::Erase::Blocks`]).
        ///
        /// True only where the board's documents name a flash part whose own datasheet specifies
        /// that command. Everywhere else the write erases a 4 KiB sector at a time, which every
        /// part takes.
        block_erase: bool,
    },
    /// An RP2040 over a general-purpose SWD probe, by the chip's own bootrom flash API.
    ///
    /// **A SEPARATE VARIANT FROM THE RP2350's, for the reason the two micro:bit variants are
    /// separate: the parts are not interchangeable and the write path checks which one answered
    /// before it erases.** The bootroms differ in the magic that identifies them, in the layout of
    /// the table their functions are found through, and -- the one that destroys a board -- in
    /// whether the erase and program calls take an address in the execute-in-place window or an
    /// offset from the start of flash. One variant covering both would have to pick.
    Rp2040Probe {
        /// Where the image belongs in the chip's address space.
        base: u32,
    },
    /// The ST-LINK soldered to a NUCLEO or Discovery board, driving the part's own flash controller.
    ///
    /// **THIS IS THE BOARD'S OWN MECHANISM, SO IT IS A DEFAULT AND NOT AN ALTERNATE.** The rule is
    /// the one every other row follows -- whatever needs no hardware the owner does not already
    /// have -- and somebody holding a NUCLEO already has the debugger, because it is soldered to
    /// the board. `--via probe` still means an EXTERNAL probe and is a different route.
    StlinkOnboard {
        /// Which family's flash controller to drive. A key into constants, not a mechanism: the
        /// sequencing is identical and only the register addresses and page size differ.
        family: StFamily,
        /// Which ST-LINK generation is fitted, from [`lamella_stlink::product_id`].
        ///
        /// **A BOARD FACT AND NOT A FAMILY ONE.** An STM32L0 NUCLEO may be fitted with a V2-1
        /// (`0x374b`) while a U5A5 carries a V3 (`0x374e`), so a route that assumed one generation
        /// per family would open the wrong device or none.
        probe_id: u16,
    },
    /// The EDBG soldered to an Xplained board, driving the part's own flash controller.
    ///
    /// **THE BOARD'S OWN MECHANISM, SO IT IS A DEFAULT AND NOT AN ALTERNATE** -- the same rule every
    /// other row follows. Somebody holding an Xplained kit already has the debugger, because it is
    /// on the board.
    EdbgOnboard {
        /// Which controller to drive. A key into routines, not a mechanism.
        family: SamFamily,
        /// Which EDBG product id this kit reports, from `bsp/boards/<board>/board.toml`'s
        /// `usb_pid`.
        ///
        /// **A BOARD FACT AND NOT A FAMILY ONE**, exactly as `probe_id` is on
        /// [`Programmer::StlinkOnboard`]: two SAM D21 kits answer `0x2169` and three Xplained Pro
        /// kits answer `0x2111`, so the pair narrows to a KIT family and never to a board. The
        /// serial rung below it is what settles which board.
        probe_id: u16,
    },
    /// An external SWD probe, driving a SAM part's own flash controller.
    ///
    /// **THE DEFAULT ON A BOARD THAT HAS NO DEBUGGER AT ALL, WHICH IS NOT AN EXCEPTION TO THE
    /// DEFAULT RULE BUT THE RULE WITH NOTHING TO CHOOSE FROM.** Every other route here prefers
    /// hardware the owner already has; an Arduino Due's programming port is a serial bridge to the
    /// part's boot ROM and nothing on the board speaks SWD. So there is no cheaper route to prefer,
    /// and this one is the board's own -- reached through the debug header, with a probe the owner
    /// supplies.
    ///
    /// It answers `None` for [`Programmer::usb_identity`] for the same reason a Pico's probe route
    /// does: every candidate is a separate piece of hardware that could be wired to anything, so
    /// several of them IS ambiguous and gets refused rather than guessed at.
    SamExternalProbe {
        /// Which controller to drive. A key into routines, not a mechanism.
        family: SamFamily,
    },
    /// An external SWD probe, driving an STM32 part's own flash controller.
    ///
    /// The route for an STM32 board with no debugger soldered to it -- an Arduino GIGA R1 WiFi or a
    /// Portenta H7 -- reached through its debug header with a probe the owner supplies: a CMSIS-DAP
    /// probe, or an ST-LINK. It drives the same family plan as [`Programmer::StlinkOnboard`], so the
    /// flash sequence is the same and only the probe differs. A named serial selects the probe, and
    /// the USB identity of the device carrying it decides which kind it is -- see
    /// [`external_probe_for`]. With no serial named, every attached CMSIS-DAP probe is a candidate
    /// and several are refused rather than guessed between, which is why it answers `None` for
    /// [`Programmer::usb_identity`], as [`Programmer::SamExternalProbe`] does.
    StExternalProbe {
        /// Which family's flash plan to drive.
        family: StFamily,
    },
    /// An STM32 board's own system bootloader, over USB DFU, with no probe attached.
    ///
    /// **THE BOARD's OWN MECHANISM, SO A DEFAULT AND NOT AN ALTERNATE.** The bootloader is in the
    /// part's ROM, so reaching it takes no probe: a USB connection to the part's DFU pins and a reset
    /// with its boot pin set. `--via probe` still means an external probe, and on such a board that
    /// is the alternate.
    ///
    /// It answers `None` for [`Programmer::usb_identity`], as the volume route does: no probe is
    /// involved, and the bootloader is chosen among the attached ones by
    /// [`crate::dfu::choose_device`].
    StDfu {
        /// Which family's plan the addresses come from. Its parts' bootloader is
        /// [`StFamily::system_bootloader`].
        family: StFamily,
    },
    /// An Espressif chip's own ROM, over the serial port of the chip's USB-Serial-JTAG controller.
    ///
    /// **IT NEEDS NO PROBE, AND THE ROM CHECKS THE WRITE ITSELF.** The ROM erases what a write declares, and
    /// inflates the compressed image as it writes it. It then reads the flash back to work out its MD5,
    /// which the write compares with the image's. It hands the flash's own bytes over 64 at a time, so a
    /// write reads a header or a table that way and never a whole image. The controller's USB serial
    /// number is the chip's MAC address, so the port is found by that address, and the ROM reads the same
    /// address from the chip's eFuses before anything is erased.
    ///
    /// It answers `None` for [`Programmer::usb_identity`]: no probe is involved, and the port is
    /// chosen among the attached ones by [`esp::serial_port_among`].
    EspRomSerial {
        /// The chip, whose row of the chip table gives its identity eFuses and, where the table holds
        /// them, how its ROM boots an image and speaks the serial protocol. A chip whose row lacks
        /// either is refused before anything is opened ([`esp::serial_route_facts`]).
        chip: &'static lamella_esp_chip::EspChip,
        /// The board's flash: its size, which a write describes to the ROM, and the mode and clock
        /// that the header of an image the ROM loads asks the ROM for.
        flash: lamella_esp_image::FlashSettings,
    },
    /// An Espressif chip's own JTAG, through its USB-Serial-JTAG controller.
    ///
    /// **THE CHIP's OWN PROBE, SO IT NEEDS NONE.** The controller that presents the chip's serial
    /// port also presents a JTAG interface to the chip's RISC-V Debug Module, reached through the
    /// board's USB connector. Routines run from the chip's RAM drive the SPI flash beside it, and
    /// every byte written is read back. The controller's USB serial number is the chip's MAC address,
    /// so the controller is found by that address, and the chip reads the same address from its
    /// eFuses before anything is erased.
    EspUsbJtag {
        /// The chip, whose row of the chip table gives its identity eFuses and, where the table holds
        /// them, how its ROM boots an image and what reaches its flash: its flash pins and the RAM its
        /// routines are staged in. A chip whose row lacks either is refused before anything is opened
        /// ([`esp::jtag_route_facts`]).
        chip: &'static lamella_esp_chip::EspChip,
        /// The board's flash: its size, which an image must fit, and the mode and clock that the
        /// header of an image the ROM loads asks the ROM for.
        flash: lamella_esp_image::FlashSettings,
    },
}

/// A Microchip SAM family, as far as flashing is concerned.
///
/// **IT GROWS WITH ROUTES, NEVER WITH DRIVERS**, on the same rule [`StFamily`] follows:
/// `lamella-cmsis-dap-sam` carries EEFC and FLASHCALW routines for families that have no variant
/// here, and that gap is the design. A variant added ahead of a route contract would let a caller
/// name a path nothing implements.
///
/// **THE TWO HERE SHARE AN IDENTITY MECHANISM AND THE OTHERS DO NOT**, which is why they arrived
/// together: both answer the DSU's `DID` and report their geometry through `NVMCTRL_PARAM`. An EEFC
/// part is identified through `CHIPID` instead, and a SAM4L through its own parameter block, so
/// those need an identify of their own rather than another row in a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamFamily {
    /// SAM D10, D11, D21, and the SAM W25 module's D21. NVMCTRL, erased by ROW of four pages.
    Samd21,
    /// SAM D5x and E5x. NVMCTRL, erased by 8 KiB block, with its command register where the D21
    /// puts its configuration register.
    ///
    /// **THIS DOES NOT COVER THE SAM E51**, whose `SERIES` is `0x1` where this line's guard requires
    /// `0x4`, and that is not a gap in the guard.
    Same54,
    /// SAM4E and SAM4N: one EEFC controller fronting ONE plane, 512-byte pages, erased eight pages
    /// at a time.
    ///
    /// **SINGLE-PLANE PARTS ONLY, AND THAT IS THE WHOLE REASON THIS IS NOT CALLED `Sam4s`.** The
    /// same `Sam4sFlash` routines drive the SAM4S, but an ATSAM4SD32 is TWO planes with two
    /// controllers, and which controller fronts which address window is decided by a `GPNVM2` swap
    /// bit rather than by the address. Getting that wrong fills one plane's write latch and programs
    /// the other -- so a variant that covered both would have to choose a controller it cannot
    /// choose correctly from an address alone.
    ///
    /// Driven on a SAM4E and a SAM4N: erase, write, verify, restore, dumps hashed.
    Sam4Eefc,
    /// SAM4L: FLASHCALW, a controller from the AVR32 UC3 line with a PicoCache in front of it.
    ///
    /// **IT SHARES THE SAM4 NAME AND NOT ONE CONSTANT WITH THE EEFC**, which is why it is a variant
    /// rather than another part on [`SamFamily::Sam4Eefc`]: the key is `0xA5` where an EEFC's is
    /// `0x5A`, the command error sits at the bit an EEFC uses for a programming failure, and the
    /// array is mapped at zero rather than at `0x00400000`.
    ///
    /// Driven on an ATSAM4LC8C: a page erased, programmed and verified word for word in two rounds
    /// -- the second is the one that carries the evidence -- and a 512 KB dump hashed identical
    /// before and after.
    Sam4l,
    /// SAM3X and SAM3A: an EEFC of the SAM4S's shape with 256-byte pages, TWO 256 KB planes behind
    /// two controllers -- and **no page-erase command at all**.
    ///
    /// **THE COMMAND SET JUMPS `EA` 0x05 STRAIGHT TO `SLB` 0x08**, so the only erase below a whole
    /// plane is the one folded into `EWP`, which erases the page it is about to write. That makes
    /// "always pre-erase" wrong here in a way no data descriptor could carry: a pre-erase pass
    /// would erase every page twice, and the only bulk erase available takes a WHOLE PLANE and so
    /// destroys flash the image does not cover.
    ///
    /// Driven on an ATSAM3X8E.
    Sam3x,
    /// The dual-plane SAM4S: an ATSAM4SD16 or ATSAM4SD32, whose flash is TWO planes behind TWO
    /// EEFCs.
    ///
    /// **THE SIBLING OF [`SamFamily::Sam4Eefc`] AND NOT A SUPERSET OF IT.** Every register, command
    /// and granule is the same; what differs is that an address alone does not name a controller,
    /// because `GPNVM2` swaps which plane sits in which window. That is not a constant a data
    /// descriptor could carry -- it is a fuse, read from the part -- so it is a variant, and the
    /// single-plane one stays single-plane by name.
    ///
    /// Driven on an ATSAM4SD32C, dual-plane and `GPNVM2` paths included.
    Sam4sDual,
}

/// Which register a SAM route reads to find out what it is pointed at.
///
/// **IT IS A PROPERTY OF THE FAMILY AND NOT OF THE BOARD**, and stating it once is what stops the
/// wrong reader being pointed at a part that has no such register: a SAM4 has no DSU, a SAM3X's
/// `CHIPID` is not a SAM4's, and each wrong address decodes to SOMETHING.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamIdentity {
    /// The DSU's `DID`, which the NVMCTRL families answer.
    Dsu,
    /// The SAM4 `CHIPID` pair, accepted for these CSP family names.
    ///
    /// **A LIST, BECAUSE THAT TABLE SPANS FAMILIES THAT DO NOT SHARE A CONTROLLER.**
    /// `lamella_cmsis_dap_sam::sam4_identify` will name a SAM4L to a caller driving an EEFC, and
    /// its own table carries a warning saying so. Naming the families a route drives is what turns
    /// that warning into a refusal.
    Sam4Chipid(&'static [&'static str]),
    /// The SAM3X / SAM3A `CHIPID`, which is at a different address and carries its member in the
    /// `CIDR` alone.
    Sam3xChipid,
}

impl SamFamily {
    /// The controller this family's routines drive, named for a refusal.
    pub fn controller(self) -> &'static str {
        match self {
            SamFamily::Samd21 => "SAM D10/D11/D21 NVMCTRL",
            SamFamily::Same54 => "SAM D5x/E5x NVMCTRL",
            SamFamily::Sam4Eefc => "single-plane SAM4 EEFC",
            SamFamily::Sam4l => "SAM4L FLASHCALW",
            SamFamily::Sam3x => "SAM3X/A EEFC",
            SamFamily::Sam4sDual => "dual-plane SAM4S EEFC",
        }
    }

    /// Where this family maps its flash array, which is the address an image for it is written
    /// from.
    ///
    /// **ONE STATEMENT OF IT.** [`Programmer::flash_base`] answers this question for a route and
    /// [`crate::backends::SamProbe`] answers it for a backend, and `lamella_flash_backend::flash`
    /// compares the two before it erases anything -- so if they disagree the write refuses as
    /// `WrongBase` and nothing is erased. Both sides call this, which is what keeps them from
    /// disagreeing.
    ///
    /// **THE ANSWER IS NOT "SAM", IT IS PER FAMILY**: the NVMCTRL parts and the SAM4L boot from
    /// zero and the EEFC parts do not.
    pub fn flash_base(self) -> u32 {
        match self {
            SamFamily::Samd21 | SamFamily::Same54 => lamella_cmsis_dap_sam::SAM_NVMCTRL_FLASH_BASE,
            SamFamily::Sam4Eefc => lamella_cmsis_dap_sam::SAM4E_FLASH_BASE,
            SamFamily::Sam4l => lamella_cmsis_dap_sam::SAM4L_FLASH_BASE,
            SamFamily::Sam3x => lamella_cmsis_dap_sam::SAM3X_FLASH0_BASE,
            SamFamily::Sam4sDual => lamella_cmsis_dap_sam::SAM4S_FLASH0_BASE,
        }
    }

    /// Which register names the part in front of this route.
    ///
    /// **THREE MECHANISMS, AND A ROUTE HAS TO SAY WHICH ONE IT SPEAKS.** A SAM D21 or E5x answers a
    /// DSU; a SAM4 has no DSU at all and answers `CHIPID` at `0x400E_0740`; a SAM3X answers
    /// `CHIPID` too, 0x200 further up. Reading the wrong one decodes whatever happens to sit at
    /// that address on that part and then decides whether to erase flash on what it found.
    pub fn identity_register(self) -> SamIdentity {
        match self {
            SamFamily::Samd21 | SamFamily::Same54 => SamIdentity::Dsu,
            SamFamily::Sam4Eefc => SamIdentity::Sam4Chipid(&["sam4e", "sam4n", "sam4s"]),
            SamFamily::Sam4l => SamIdentity::Sam4Chipid(&["sam4l"]),
            SamFamily::Sam3x => SamIdentity::Sam3xChipid,
            SamFamily::Sam4sDual => SamIdentity::Sam4Chipid(&["sam4s"]),
        }
    }

    /// What a DSU `DID` reading settles, said plainly enough that a caller cannot mistake it for
    /// more.
    ///
    /// **IT NAMES A CONTROLLER, NOT A BOARD.** Every SAM D21 on a bench answers the same processor,
    /// family and series fields, so this settles which flash routines apply and settles nothing
    /// about which of them is on the wire.
    pub fn what(self) -> &'static str {
        match self {
            SamFamily::Samd21 => {
                "a SAM D10/D11/D21 -- the controller, which every part in that line answers, not this board"
            }
            SamFamily::Same54 => {
                "a SAM D5x/E5x -- the controller, which every part in that line answers, not this board"
            }
            SamFamily::Sam4Eefc => {
                "a single-plane SAM4 behind one EEFC -- the controller, not this board"
            }
            SamFamily::Sam4l => "a SAM4L behind FLASHCALW -- the controller, not this board",
            SamFamily::Sam3x => "a SAM3X/A behind two EEFCs -- the controller, not this board",
            SamFamily::Sam4sDual => {
                "a dual-plane SAM4S behind two EEFCs -- the controller, not this board"
            }
        }
    }
}

/// An STM32 family, as far as flashing is concerned.
///
/// **IT GROWS WITH BACKENDS, NEVER WITH PRIMITIVES.** `lamella-cmsis-dap-stm32` carries flash-size
/// registers and erase/program primitives for families that have no variant here, and the gap is
/// the design rather than a backlog: a family belongs here only once something implements the
/// route contract for it and has driven a part. A variant added ahead of that would let a caller
/// NAME a route that has never been run, which is the thing `alternate: None` refuses to do one
/// level up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StFamily {
    /// STM32L0. Erases to ZERO, unlike every other part this tree programs.
    ///
    /// Driven on a NUCLEO-L073RZ, a NUCLEO-L011K4 and a NUCLEO-L053R8.
    L0,
    /// STM32C0 (RM0490). 2 KB pages, a 64-bit double word, one lock.
    ///
    /// **REACHABLE FROM AN EXAMPLE AND NOT FROM A BOARD**, because no STM32C0 board has a `bsp/`
    /// entry for a row to name. It belongs here on this enum's own terms -- the family is driven
    /// and the route contract is implemented for it -- and what a caller cannot do is select it by
    /// board id until a board file exists.
    C0,
    /// STM32L4 (RM0351: L47x/L48x/L49x/L4Ax). 2 KB pages, a 64-bit double word, two banks behind
    /// ONE lock.
    ///
    /// **ITS IDENTITY REGISTER IS AT THE F4/F7 DEBUG-REGION ADDRESS, NOT ITS L0 SIBLING'S**, which
    /// is the number a family-by-name guess gets wrong.
    L4,
    /// STM32H7 (RM0399: H745/H747/H755/H757). 128 KB sectors, a 32-byte flash word, and **two
    /// independently locked banks** -- a bank-2 address driven through bank 1's registers does
    /// nothing and reports success.
    ///
    /// Driven on a NUCLEO-H755ZI-Q: 2 MB backed up, written, restored, whole-flash hash identical.
    H7,
    /// STM32U5 (RM0456). 8 KB pages, a 128-bit quad-word, two banks behind ONE lock.
    ///
    /// Driven on a NUCLEO-U5A5ZJ-Q: 4 MB restored and hash-verified against the backup taken first.
    U5,
    /// STM32F7 (RM0385: F74x/F75x; RM0410: F76x/F77x). Sectors of 32, 128 and 256 KB in one array, a
    /// 32-bit word, one lock. The sector map is read from the part, and an F76x in dual-bank mode is
    /// refused.
    F7,
    /// STM32F0 (RM0091), the F07x and the F09x: 2 KB pages, a 16-bit half-word, one lock.
    ///
    /// **THE PAGE SIZE IS THE GROUP's, NOT THE FAMILY's.** RM0091 gives the F03x, F04x and F05x pages
    /// of 1 KB, so a part answering one of their `DEV_ID`s is refused at its identity rather than
    /// erased at the F07x's stride.
    F0,
    /// STM32F4 (RM0090), the F42x and the F43x: sectors of 16, 64 and 128 KB, a 32-bit word, one lock,
    /// and on a 2 MB part two banks. The sector map is read from the part.
    ///
    /// **BANK 2's SECTORS ARE NOT COMMANDED BY THEIR NUMBERS.** RM0090 3.9.8 gives sector 12 the
    /// `SNB` value `0b10000`, so an erase writes the value the manual gives each sector. A 1 MB part
    /// whose `DB1M` option splits it into two banks is refused, and so is any part answering another
    /// `DEV_ID`: the F405 and F407 answer `0x413`.
    F4,
}

impl StFamily {
    /// What this family is called, for a refusal that has to name it.
    pub fn name(self) -> &'static str {
        match self {
            StFamily::L0 => "STM32L0",
            StFamily::C0 => "STM32C0",
            StFamily::L4 => "STM32L4",
            StFamily::H7 => "STM32H7",
            StFamily::U5 => "STM32U5",
            StFamily::F7 => "STM32F7",
            StFamily::F0 => "STM32F07x/F09x",
            StFamily::F4 => "STM32F42x/F43x",
        }
    }
}
impl Programmer {
    /// What this mechanism is, for a person reading the output.
    pub fn description(self) -> &'static str {
        match self {
            Programmer::MicrobitV1Daplink | Programmer::MicrobitV2Daplink => {
                "the board's on-board DAPLink probe, over SWD"
            }
            Programmer::Uf2Volume { .. } => "the board's bootloader volume, by copying the image",
            Programmer::Rp2350Probe { .. } | Programmer::Rp2040Probe { .. } => {
                "an SWD probe, by the chip's own bootrom flash API"
            }
            Programmer::StlinkOnboard { .. } => {
                "the ST-LINK on the board, by the part's own flash controller"
            }
            Programmer::EdbgOnboard { .. } => {
                "the EDBG on the board, by the part's own flash controller"
            }
            Programmer::SamExternalProbe { .. } | Programmer::StExternalProbe { .. } => {
                "an external SWD probe, by the part's own flash controller"
            }
            Programmer::StDfu { .. } => "the part's system bootloader, over USB DFU",
            Programmer::EspRomSerial { .. } => {
                "the chip's ROM, over the serial port of its USB-Serial-JTAG controller"
            }
            Programmer::EspUsbJtag { .. } => "the chip's own JTAG, over its USB-Serial-JTAG controller",
        }
    }

    /// Whether this mechanism reaches the part through a debug probe.
    ///
    /// **IT IS WHAT MAKES `--via probe` ANSWERABLE ON A BOARD WITH ONE ROUTE.** A board whose only
    /// route is ALREADY a probe must not be reported as having no probe route: that is true of the
    /// `alternate` field and false of the board, on an Arduino Due, a micro:bit and every NUCLEO.
    /// `--via` chooses BETWEEN routes; a caller asking for a probe wants to know whether it is
    /// already getting one.
    pub fn writes_over_a_probe(self) -> bool {
        match self {
            Programmer::Uf2Volume { .. } => false,
            Programmer::StDfu { .. } => false,
            Programmer::EspRomSerial { .. } => false,
            Programmer::EspUsbJtag { .. } => true,
            Programmer::MicrobitV1Daplink
            | Programmer::MicrobitV2Daplink
            | Programmer::Rp2350Probe { .. }
            | Programmer::Rp2040Probe { .. }
            | Programmer::StlinkOnboard { .. }
            | Programmer::EdbgOnboard { .. }
            | Programmer::SamExternalProbe { .. }
            | Programmer::StExternalProbe { .. } => true,
        }
    }

    /// Whether this mechanism writes a board's flash regions beside an image ([`write_regions`]): an
    /// RP2350's probe route, its drive route, whose boot ROM also answers PICOBOOT, and the route through an
    /// Espressif chip's ROM.
    pub fn writes_regions(self) -> bool {
        matches!(
            self,
            Programmer::Rp2350Probe { .. }
                | Programmer::Uf2Volume { family: RP2350_UF2_FAMILY, .. }
                | Programmer::EspRomSerial { .. }
        )
    }

    /// The address that the offsets of a flash region's record count from: the flash's first byte. An
    /// Espressif route writes by offsets in the flash, which begin at 0 whatever the offset an image is written from.
    ///
    /// # Errors
    /// As [`flash_base`](Self::flash_base).
    fn regions_from(self) -> Result<u32, String> {
        if self.esp_chip().is_some() { Ok(0) } else { self.flash_base() }
    }

    /// The board's flash on an Espressif route, which a linked program is laid out for
    /// ([`prepare_image`]); `None` for a route to any other part.
    pub fn esp_flash(self) -> Option<lamella_esp_image::FlashSettings> {
        match self {
            Programmer::EspRomSerial { flash, .. } | Programmer::EspUsbJtag { flash, .. } => Some(flash),
            _ => None,
        }
    }

    /// The Espressif chip this route writes, whose ROM boots the image a linked program is laid out
    /// as ([`prepare_image`]); `None` for a route to any other part.
    pub fn esp_chip(self) -> Option<&'static lamella_esp_chip::EspChip> {
        match self {
            Programmer::EspRomSerial { chip, .. } | Programmer::EspUsbJtag { chip, .. } => Some(chip),
            Programmer::MicrobitV1Daplink
            | Programmer::MicrobitV2Daplink
            | Programmer::Uf2Volume { .. }
            | Programmer::Rp2350Probe { .. }
            | Programmer::Rp2040Probe { .. }
            | Programmer::StlinkOnboard { .. }
            | Programmer::EdbgOnboard { .. }
            | Programmer::SamExternalProbe { .. }
            | Programmer::StExternalProbe { .. }
            | Programmer::StDfu { .. } => None,
        }
    }

    /// The attach under reset a write over this route runs before it touches flash, or `None` for a
    /// write that attaches without holding the core in reset.
    ///
    /// **READ FROM THE PLAN THE WRITE ITSELF FOLLOWS**, so a tool that reads a part ahead of a write
    /// -- a backup -- reaches it the way the write will, and never holds in reset a part whose
    /// write does not: some parts do not answer their debug port while they are held.
    pub fn under_reset(self) -> Option<UnderReset> {
        match self {
            Programmer::StlinkOnboard { family, .. } | Programmer::StExternalProbe { family } => {
                let plan = family.plan();
                plan.attach_under_reset
                    .then_some(UnderReset { low_power_debug: plan.low_power_debug })
            }
            Programmer::MicrobitV1Daplink
            | Programmer::MicrobitV2Daplink
            | Programmer::Uf2Volume { .. }
            | Programmer::Rp2350Probe { .. }
            | Programmer::Rp2040Probe { .. }
            | Programmer::EdbgOnboard { .. }
            | Programmer::SamExternalProbe { .. }
            | Programmer::StDfu { .. }
            | Programmer::EspRomSerial { .. }
            | Programmer::EspUsbJtag { .. } => None,
        }
    }

    /// Whether a board reached this way can also be written by copying the image onto a bootloader
    /// volume -- the drive a part's boot ROM presents over USB.
    ///
    /// True of the RP2040 and the RP2350, whose boot ROM presents one, and of that volume route
    /// itself. False everywhere else: a board may carry a debugger whose firmware presents a drive,
    /// but that drive belongs to the debugger, and this verb does not write it.
    fn has_bootloader_volume_route(self) -> bool {
        match self {
            Programmer::Uf2Volume { .. }
            | Programmer::Rp2350Probe { .. }
            | Programmer::Rp2040Probe { .. } => true,
            Programmer::MicrobitV1Daplink
            | Programmer::MicrobitV2Daplink
            | Programmer::StlinkOnboard { .. }
            | Programmer::EdbgOnboard { .. }
            | Programmer::SamExternalProbe { .. }
            | Programmer::StExternalProbe { .. }
            | Programmer::StDfu { .. }
            | Programmer::EspRomSerial { .. }
            | Programmer::EspUsbJtag { .. } => false,
        }
    }

    /// The address this mechanism writes an image from.
    ///
    /// **ONE PLACE STATES IT, so the address a `build --format` file declares is the address a
    /// write actually uses.** A file that said one thing while the writer did another would be
    /// wrong in the way nothing catches: it would flash correctly here and be rejected, or
    /// misplaced, by somebody else's programmer.
    ///
    /// # Errors
    /// An Espressif route whose chip's row of the chip table does not say where its ROM boots an
    /// image from: no image can be placed for it.
    pub fn flash_base(self) -> Result<u32, String> {
        Ok(match self {
            Programmer::MicrobitV1Daplink | Programmer::MicrobitV2Daplink => 0,
            Programmer::Uf2Volume { base, .. } => base,
            Programmer::Rp2350Probe { base, .. } | Programmer::Rp2040Probe { base } => base,
            Programmer::StlinkOnboard { family, .. }
            | Programmer::StExternalProbe { family }
            | Programmer::StDfu { family } => family.plan().flash_base,
            Programmer::EdbgOnboard { family, .. } => family.flash_base(),
            Programmer::SamExternalProbe { family } => family.flash_base(),
            Programmer::EspRomSerial { chip, .. } | Programmer::EspUsbJtag { chip, .. } => match chip.boot {
                Some(boot) => boot.flash_offset,
                None => {
                    return Err(format!(
                        "the chip table does not say where the {}'s ROM boots an image from, so lamella cannot place \
                         an image for it",
                        chip.name
                    ))
                }
            },
        })
    }

    /// The format an image must be written in to reach this mechanism, where the mechanism decides
    /// it. A probe takes raw bytes; a bootloader volume takes a file, and which file matters.
    pub fn required_format(self) -> Option<crate::artifact::Format> {
        match self {
            Programmer::MicrobitV1Daplink | Programmer::MicrobitV2Daplink => None,
            Programmer::Uf2Volume { family, .. } => Some(crate::artifact::Format::Uf2 { family }),
            Programmer::Rp2350Probe { .. } | Programmer::Rp2040Probe { .. } => None,
            Programmer::StlinkOnboard { .. } | Programmer::StExternalProbe { .. } => None,
            Programmer::StDfu { .. } => None,
            Programmer::EdbgOnboard { .. } | Programmer::SamExternalProbe { .. } => None,
            Programmer::EspRomSerial { .. } | Programmer::EspUsbJtag { .. } => None,
        }
    }

    /// How many of this route's units `bytes` amounts to, named.
    ///
    pub fn units(self, bytes: usize) -> String {
        match self {
            Programmer::MicrobitV1Daplink | Programmer::MicrobitV2Daplink => {
                format!("{} words", bytes.div_ceil(4))
            }
            Programmer::Uf2Volume { .. } => format!("{} blocks", bytes / UF2_BLOCK),
            Programmer::Rp2350Probe { .. } | Programmer::Rp2040Probe { .. } => {
                format!("{} words", bytes.div_ceil(4))
            }
            Programmer::StlinkOnboard { family, .. }
            | Programmer::StExternalProbe { family }
            | Programmer::StDfu { family } => {
                let plan = family.plan();
                format!(
                    "{} {}",
                    bytes.div_ceil(plan.program_align as usize),
                    plan.unit
                )
            }
            Programmer::EdbgOnboard { .. } | Programmer::SamExternalProbe { .. } => {
                format!("{} words", bytes.div_ceil(4))
            }
            Programmer::EspRomSerial { .. } => format!("{} sectors", bytes.div_ceil(4096)),
            Programmer::EspUsbJtag { .. } => format!("{} sectors", bytes.div_ceil(4096)),
        }
    }

    /// The USB vendor and product this mechanism's probes present, taken from the crate that owns
    /// the fact rather than restated here.
    ///
    /// **`Some` IS WHAT MAKES AN ON-BOARD DEBUGGER UNAMBIGUOUS, and that is the whole reason this
    /// exists.** A debugger soldered to a board is bound to that board by construction: it cannot
    /// be the one wired to something else. So a bench holding a micro:bit AND an external probe has
    /// no ambiguity to resolve -- the filter simply does not see the external one, and the board
    /// the reader named is written by its own debugger without a question being asked.
    ///
    /// `None` says the opposite and means it: every candidate is a separate piece of hardware that
    /// could be attached to any board, so several of them IS ambiguous and gets refused.
    pub fn usb_identity(self) -> Option<(u16, u16)> {
        match self {
            Programmer::MicrobitV1Daplink | Programmer::MicrobitV2Daplink => {
                Some(lamella_cmsis_dap_nrf::MICROBIT_DAPLINK)
            }
            Programmer::Uf2Volume { .. } | Programmer::StDfu { .. } => None,
            Programmer::Rp2350Probe { .. } | Programmer::Rp2040Probe { .. } => None,
            Programmer::StlinkOnboard { probe_id, .. } => {
                Some((lamella_stlink::ST_VENDOR_ID, probe_id))
            }
            Programmer::EdbgOnboard { probe_id, .. } => {
                Some((lamella_cmsis_dap_sam::EDBG_VENDOR_ID, probe_id))
            }
            Programmer::SamExternalProbe { .. } | Programmer::StExternalProbe { .. } => None,
            Programmer::EspRomSerial { .. } => None,
            Programmer::EspUsbJtag { .. } => {
                Some((lamella_esp_chip::ESPRESSIF_VID, lamella_esp_chip::USB_SERIAL_JTAG_PID))
            }
        }
    }
}
/// The RP2350 in its Arm secure profile, as its bootloader checks it. `bin2uf2` states the same
/// number and this is the second place it appears; when a third wants it, it wants a home in
/// `lamella-wire` beside the other wire-visible identifiers rather than a third copy.
pub const RP2350_UF2_FAMILY: u32 = 0xe48b_ff59;
/// The RP2040's family id, for the same bootloader on the older part.
pub const RP2040_UF2_FAMILY: u32 = 0xe48b_ff56;
/// Where an RP2350 or RP2040 image belongs: the base of execute-in-place flash.
pub const RP2_XIP_BASE: u32 = 0x1000_0000;
/// Every board this build can write, and how.
pub const PROGRAMMING: &[Programming] = &[
    Programming {
        board: "bbc-micro-bit-v1",
        aot_target: Some("microbit"),
        programmer: Programmer::MicrobitV1Daplink,
        alternate: None,
    },
    Programming {
        board: "bbc-micro-bit-v2",
        aot_target: Some("nrf52833"),
        programmer: Programmer::MicrobitV2Daplink,
        alternate: None,
    },
    Programming {
        board: "raspberrypi-pico-2",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true }),
    },
    Programming {
        board: "raspberrypi-pico-2-w",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true }),
    },
    Programming {
        board: "pimoroni-pico-plus-2",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true }),
    },
    Programming {
        board: "pimoroni-pico-plus-2-w",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true }),
    },
    Programming {
        board: "pimoroni-pico-lipo-2",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true }),
    },
    Programming {
        board: "pimoroni-pico-lipo-2-xl-w",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true }),
    },
    Programming {
        board: "adafruit-feather-rp2350-hstx",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: false }),
    },
    Programming {
        board: "adafruit-feather-rp2350-hstx-psram",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: false }),
    },
    Programming {
        board: "adafruit-metro-rp2350",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: false }),
    },
    Programming {
        board: "adafruit-metro-rp2350-psram",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: false }),
    },
    Programming {
        board: "sparkfun-iot-redboard-rp2350",
        aot_target: Some("rp2350"),
        programmer: Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true }),
    },
    Programming {
        board: "raspberrypi-pico",
        aot_target: Some("rp2040"),
        programmer: Programmer::Uf2Volume {
            family: RP2040_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2040Probe { base: RP2_XIP_BASE }),
    },
    Programming {
        board: "raspberrypi-pico-w",
        aot_target: Some("rp2040"),
        programmer: Programmer::Uf2Volume {
            family: RP2040_UF2_FAMILY,
            base: RP2_XIP_BASE,
        },
        alternate: Some(Programmer::Rp2040Probe { base: RP2_XIP_BASE }),
    },
    Programming {
        board: "st-nucleo-l053r8",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::L0,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "st-nucleo-l011k4",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::L0,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "st-nucleo-h755zi-q",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::H7,
            probe_id: lamella_stlink::product_id::V3E,
        },
        alternate: None,
    },
    Programming {
        board: "st-nucleo-u5a5zj-q",
        aot_target: Some("stm32u5a5"),
        programmer: Programmer::StlinkOnboard {
            family: StFamily::U5,
            probe_id: lamella_stlink::product_id::V3E,
        },
        alternate: None,
    },
    Programming {
        board: "st-nucleo-l476rg",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::L4,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "st-stm32f746g-disco",
        aot_target: Some("stm32f746"),
        programmer: Programmer::StlinkOnboard {
            family: StFamily::F7,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "st-stm32f769i-disco",
        aot_target: Some("stm32f769"),
        programmer: Programmer::StlinkOnboard {
            family: StFamily::F7,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "st-nucleo-f091rc",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::F0,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "st-stm32072b-eval",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::F0,
            probe_id: lamella_stlink::product_id::V2,
        },
        alternate: None,
    },
    Programming {
        board: "st-nucleo-f429zi",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::F4,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "st-nucleo-f439zi",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::F4,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "st-stm32f429i-disco",
        aot_target: None,
        programmer: Programmer::StlinkOnboard {
            family: StFamily::F4,
            probe_id: lamella_stlink::product_id::V2_1,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam-d21-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Samd21,
            probe_id: 0x2169,
        },
        alternate: None,
    },
    Programming {
        board: "arduino-zero",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Samd21,
            probe_id: 0x2157,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam-d21-curiosity-nano",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Samd21,
            probe_id: 0x2175,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam-r21-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Samd21,
            probe_id: 0x2111,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam-d11-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Samd21,
            probe_id: 0x2111,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam-d10-xplained-mini",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Samd21,
            probe_id: 0x2145,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam-w25-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Samd21,
            probe_id: 0x2111,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam-e51-curiosity-nano",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Same54,
            probe_id: 0x2175,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam-e54-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Same54,
            probe_id: 0x2111,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam4e-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Sam4Eefc,
            probe_id: 0x2111,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam4n-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Sam4Eefc,
            probe_id: 0x2111,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam4l8-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Sam4l,
            probe_id: 0x2111,
        },
        alternate: None,
    },
    Programming {
        board: "arduino-due",
        aot_target: None,
        programmer: Programmer::SamExternalProbe {
            family: SamFamily::Sam3x,
        },
        alternate: None,
    },
    Programming {
        board: "arduino-giga-r1-wifi",
        aot_target: None,
        programmer: Programmer::StDfu {
            family: StFamily::H7,
        },
        alternate: Some(Programmer::StExternalProbe {
            family: StFamily::H7,
        }),
    },
    Programming {
        board: "arduino-portenta-h7",
        aot_target: None,
        programmer: Programmer::StExternalProbe {
            family: StFamily::H7,
        },
        alternate: None,
    },
    Programming {
        board: "microchip-sam4s-xplained-pro",
        aot_target: None,
        programmer: Programmer::EdbgOnboard {
            family: SamFamily::Sam4sDual,
            probe_id: 0x2111,
        },
        alternate: None,
    },
    Programming {
        board: "espressif-esp32-c6-devkitc-1",
        aot_target: None,
        programmer: Programmer::EspUsbJtag { chip: &lamella_esp_chip::ESP32_C6, flash: ESP32_C6_DEVKITC_1_FLASH },
        alternate: Some(Programmer::EspRomSerial { chip: &lamella_esp_chip::ESP32_C6, flash: ESP32_C6_DEVKITC_1_FLASH }),
    },
    Programming {
        board: "espressif-esp32-s31-function-coreboard-1",
        aot_target: None,
        programmer: Programmer::EspUsbJtag { chip: &lamella_esp_chip::ESP32_S31, flash: ESP32_S31_FUNCTION_COREBOARD_1_FLASH },
        alternate: Some(Programmer::EspRomSerial { chip: &lamella_esp_chip::ESP32_S31, flash: ESP32_S31_FUNCTION_COREBOARD_1_FLASH }),
    },
    Programming {
        board: "espressif-esp32-p4x-function-ev-board",
        aot_target: None,
        programmer: Programmer::EspRomSerial { chip: &lamella_esp_chip::ESP32_P4, flash: ESP32_P4_BOARDS_FLASH },
        alternate: None,
    },
    Programming {
        board: "m5stack-corep4x",
        aot_target: None,
        programmer: Programmer::EspRomSerial { chip: &lamella_esp_chip::ESP32_P4, flash: ESP32_P4_BOARDS_FLASH },
        alternate: None,
    },
];

/// The ESP32-C6-DevKitC-1's flash: 8 MB, the board's `[[memory]]` flash region, in DIO at 40 MHz.
///
/// The board's documents name the size alone. The chip's ROM starts a program in place by its direct
/// boot, which reads no image header, so the mode and the clock change no byte of an image for this
/// board.
const ESP32_C6_DEVKITC_1_FLASH: lamella_esp_image::FlashSettings = lamella_esp_image::FlashSettings {
    mode: lamella_esp_image::SpiMode::Dio,
    size: lamella_esp_image::FlashSize::Mb8,
    frequency_mhz: 40,
};

/// The ESP32-S31-Function-CoreBoard-1's flash: 16 MB, the board's `[[memory]]` flash region, in DIO at
/// 80 MHz, as the headers of the board's factory image ask the chip's ROM for it.
///
/// The first stage's header carries the mode and the clock, and the first stage maps the 16 MB.
const ESP32_S31_FUNCTION_COREBOARD_1_FLASH: lamella_esp_image::FlashSettings = lamella_esp_image::FlashSettings {
    mode: lamella_esp_image::SpiMode::Dio,
    size: lamella_esp_image::FlashSize::Mb16,
    frequency_mhz: 80,
};

/// The flash of the ESP32-P4X-Function-EV-Board and of the CoreP4X: 16 MB, each board's `[[memory]]` flash region, in
/// DIO at 40 MHz.
///
/// The boards' documents name the size alone. The mode and the clock go into the header of an image that this build
/// lays out for the chip's ROM, and into no other: a file that is an image already is written as it is. DIO uses the
/// four signals that every serial flash has, and 40 MHz is within what such a flash takes.
const ESP32_P4_BOARDS_FLASH: lamella_esp_image::FlashSettings = lamella_esp_image::FlashSettings {
    mode: lamella_esp_image::SpiMode::Dio,
    size: lamella_esp_image::FlashSize::Mb16,
    frequency_mhz: 40,
};
/// Whether `lamella flash` can write `board`, for the `boards` listing's coverage column.
#[must_use]
pub fn can_flash(board: &str) -> bool {
    PROGRAMMING.iter().any(|row| row.board == board)
}
/// The first four bytes of a PICOBIN block, little-endian, as the RP2350 bootrom looks for them.
///
/// One place states it here and `lamella_aot::build`'s `rp2350_boot_image` states it where an image
/// is BUILT; the two are the same number for the same reason, and this one is a reader rather than
/// a writer.
pub const PICOBIN_BLOCK_START: u32 = 0xffff_ded3;
/// How far into flash the bootrom looks for the block.
pub const PICOBIN_SCAN_BYTES: usize = 4096;
/// Refuse an RP2350 image the bootrom would silently decline to boot.
///
/// **THE FAILURE THIS PREVENTS HAS NO SYMPTOM.** The RP2350 bootrom scans the first 4 KB of flash
/// for a PICOBIN `IMAGE_DEF` block and, finding none, simply does not boot -- no fault, no output,
/// nothing to read back. A board flashed with a correct-but-unstamped image is indistinguishable
/// from a blank one, and from a board whose program hung on its first instruction.
///
/// Images this toolchain builds carry the block already. The ones that do not are the ones this
/// verb exists for: an image somebody else's toolchain produced, where stamping is a separate step
/// in their build rather than a property of the linker output.
///
/// `chip` is the chip family of the board the image is for, as the board's facts name it
/// (`rp2350`), whether or not this build compiles for that board.
///
/// # Errors
/// When `bytes` is for an RP2350 board and carries no PICOBIN block in the scanned window.
pub fn check_rp2350_stamp(bytes: &[u8], chip: Option<&str>) -> Result<(), String> {
    if chip != Some("rp2350") {
        return Ok(());
    }
    let window = &bytes[..bytes.len().min(PICOBIN_SCAN_BYTES)];
    let found = window.chunks_exact(4).any(|word| {
        u32::from_le_bytes([word[0], word[1], word[2], word[3]]) == PICOBIN_BLOCK_START
    });
    if found {
        return Ok(());
    }
    Err(format!(
        "this image carries no PICOBIN IMAGE_DEF block in its first {} bytes, and the RP2350 \
         bootrom will not boot it.\nThere is no symptom to read back: an unstamped image looks \
         exactly like a blank chip.\nStamp it in the build that linked it -- `lamella build \
         --board <board>` stamps what it produces.",
        window.len()
    ))
}
/// Which INSTANCE of the chosen route to write to, from the option that names it.
///
/// **A DRIVE, A PROBE AND A BOOTLOADER ARE DIFFERENT QUESTIONS AND MUST NOT SHARE ONE WORD.** One
/// `--probe` naming a serial on a probe route and a drive letter on a volume route reasons that both
/// answer "which of several identical things". They are not identical things: they live in
/// different namespaces, they are discovered by different mechanisms, and a reader who typed the
/// one the route did not want got no complaint -- the value was simply passed to something that
/// interpreted it differently. A system bootloader over USB DFU is the third: `--dfu` names it,
/// and since it is not a probe, `LAMELLA_PROBE_SERIAL` does not name it either.
///
/// # Errors
/// Naming a selector the chosen route does not use. Refused rather than ignored: a `--probe`
/// silently dropped on a volume route reads as "I told it which board" while nothing was told. And
/// naming the one it uses with an empty value, which names nothing: read as no name, an empty serial
/// falls through to `LAMELLA_PROBE_SERIAL` and then to the one probe attached.
pub fn selector_for(
    programmer: Programmer,
    probe: Option<&str>,
    volume: Option<&str>,
    device: Option<&str>,
) -> Result<Option<String>, String> {
    let chosen = selector_named(programmer, probe, volume, device)?;
    let names_nothing = |value: &str| match programmer {
        Programmer::Uf2Volume { .. } | Programmer::StDfu { .. } => value.trim().is_empty(),
        _ => lamella_probe_core::selection::serial_named(value).is_empty(),
    };
    if chosen.as_deref().is_some_and(names_nothing) {
        return Err(match programmer {
            Programmer::Uf2Volume { .. } => {
                "--volume was given no drive. A bootloader drive is named as `lamella devices` lists it, under \
                 DRIVE."
            }
            Programmer::StDfu { .. } => {
                "--dfu was given no serial number. A system bootloader over USB DFU is named by its USB serial \
                 number."
            }
            Programmer::EspRomSerial { .. } | Programmer::EspUsbJtag { .. } => {
                "--probe was given no serial number. The chip's USB-Serial-JTAG controller is named by its USB \
                 serial number, which is the chip's MAC address."
            }
            _ => "--probe was given no serial number. A probe is named by its USB serial number, as `lamella \
                  devices` lists it.",
        }
        .to_owned());
    }
    Ok(chosen)
}

/// [`selector_for`]'s choice of the option the route uses, and its refusal of the others.
fn selector_named(
    programmer: Programmer,
    probe: Option<&str>,
    volume: Option<&str>,
    device: Option<&str>,
) -> Result<Option<String>, String> {
    match programmer {
        Programmer::Uf2Volume { .. } => match (probe, device) {
            (Some(_), _) => Err(
                "--probe names a debug probe, and --via volume sends this write to a bootloader \
DRIVE.\n\n\
Name the drive with --volume <name>, or leave out --via volume to write over the probe."
                    .to_owned(),
            ),
            (None, Some(_)) => Err(
                "--dfu names a system bootloader over USB DFU, and this write goes to a bootloader \
DRIVE.\n\n\
Name the drive with --volume <name>."
                    .to_owned(),
            ),
            (None, None) => Ok(volume.map(str::to_owned)),
        },
        Programmer::StDfu { .. } => match (probe, volume) {
            (Some(_), _) => Err(
                "--probe names a debug probe, and --via volume sends this write to the part's \
system bootloader over USB DFU.\n\n\
Name the bootloader with --dfu <serial-number> when several are attached, or leave out --via volume to \
write over the probe."
                    .to_owned(),
            ),
            (None, Some(_)) => Err(
                "--volume names a bootloader drive, and this write goes to the part's system bootloader \
over USB DFU, which presents none.\n\n\
Name the bootloader with --dfu <serial-number> when several are attached, or ask for the probe route \
with --via probe."
                    .to_owned(),
            ),
            (None, None) => Ok(device.map(str::to_owned)),
        },
        Programmer::EspRomSerial { .. } | Programmer::EspUsbJtag { .. } => {
            let other = match (volume, device) {
                (Some(_), _) => Some(("--volume", "a bootloader drive")),
                (None, Some(_)) => Some(("--dfu", "a system bootloader over USB DFU")),
                (None, None) => None,
            };
            match other {
                Some((option, names)) => Err(format!(
                    "{option} names {names}, and this write goes over the chip's own USB-Serial-JTAG \
controller, which presents none.\n\n\
Leave out {option}. Name the controller with --probe <serial-number> when several are attached: its USB \
serial number is the chip's MAC address."
                )),
                None => Ok(probe.map(str::to_owned)),
            }
        }
        _ => match (volume, device) {
            (Some(_), _) => Err(
                "--volume names a bootloader drive, and this write goes over a PROBE.\n\n\
Leave out --volume to write over the probe, naming it with --probe <serial-number> when several are \
attached. On a board that has a bootloader drive, --via volume asks for the drive."
                    .to_owned(),
            ),
            (None, Some(_)) => Err(
                "--dfu names a system bootloader over USB DFU, and this write goes over a PROBE.\n\n\
Name the probe with --probe <serial-number>."
                    .to_owned(),
            ),
            (None, None) => Ok(probe.map(str::to_owned)),
        },
    }
}
/// Which route to write by: the board's default, or the one `--via` asks for.
///
/// **`--via probe` IS A MANUAL OPT-IN AND NOTHING SELECTS IT AUTOMATICALLY.** A board that is both
/// in its bootloader and wired to a probe may be TWO DIFFERENT BOARDS -- the probe on one, another
/// in BOOTSEL -- and there is nothing readable that says otherwise. Choosing for the reader in
/// that state is the same mistake as picking between two mounted volumes, and its wrong outcome is
/// the same: somebody else's board takes the program and every layer reports success. The one
/// other way to the probe route is a probe named by its serial number, which [`route_for_request`]
/// takes.
///
/// `--via` names the route to take: `volume` the board's bootloader drive, or its system bootloader
/// over USB DFU; `probe` its probe route, which may be its own; and `serial-port` a chip ROM's route
/// over a serial port. A board without the route named refuses it, naming the routes it has. A board
/// whose one route is a probe refuses `--via probe` too, saying there is nothing to choose between.
///
/// # Errors
/// An unknown value, or a route the board does not have -- worded apart, because "you typed
/// something I do not know" and "this board cannot do that" send a reader to different places.
pub fn route_for(row: &Programming, via: Option<&str>) -> Result<Programmer, String> {
    match via.map(str::trim) {
        None | Some("") => Ok(row.programmer),
        Some("volume") => match std::iter::once(row.programmer)
            .chain(row.alternate)
            .find(|route| matches!(route, Programmer::Uf2Volume { .. } | Programmer::StDfu { .. }))
        {
            Some(drive) => Ok(drive),
            None => Err(match row.alternate {
                Some(alternate) => format!(
                    "{} has no bootloader drive, so --via volume cannot be honored.\n\n\
It is written by {}, and with --via {} by {}.",
                    row.board,
                    row.programmer.description(),
                    selecting_word(alternate),
                    alternate.description()
                ),
                None => format!(
                    "{} has no bootloader drive, so --via volume cannot be honored.\n\n\
Its one route is {}. Leave out --via, and the write goes that way.",
                    row.board,
                    row.programmer.description()
                ),
            }),
        },
        Some("serial-port") => std::iter::once(row.programmer)
            .chain(row.alternate)
            .find(|route| matches!(route, Programmer::EspRomSerial { .. }))
            .ok_or_else(|| {
                format!(
                    "{} has no route through a serial port in this build, so --via serial-port cannot be honored.\n\n\
It is written by {}. --via serial-port writes through an Espressif chip's ROM, over the serial port\n\
of the chip's own USB-Serial-JTAG controller.",
                    row.board,
                    row.programmer.description()
                )
            }),
        Some("probe") => match row.alternate {
            Some(alternate) if alternate.writes_over_a_probe() => Ok(alternate),
            Some(_) if row.programmer.writes_over_a_probe() => Ok(row.programmer),
            Some(_) => Err(no_probe_route(row)),
            None if row.programmer.writes_over_a_probe() => Err(format!(
                "{} has exactly one route and it is ALREADY a probe:\n{}.\n\n\
--via chooses between two routes and this board has one, so there is nothing to select.\n\
Omit it and the write goes over a probe either way.",
                row.board,
                row.programmer.description()
            )),
            None => Err(no_probe_route(row)),
        },
        Some(other) => {
            let mut message = format!(
                "--via takes `probe`, `volume` or `serial-port`, not `{other}`.

"
            );
            message.push_str(
                "  volume       copy the image to the bootloader drive. Needs no probe, and
",
            );
            message.push_str(
                "               CANNOT read the flash back to check it.
",
            );
            message.push_str(
                "  probe        write over a debug probe, which reads every byte back and
",
            );
            message.push_str(
                "               compares it.
",
            );
            message.push_str(
                "  serial-port  write through the chip's ROM over its own USB serial port.
",
            );
            message.push_str(
                "               Needs no probe, and compares the ROM's MD5 of what it wrote.

",
            );
            message.push_str("Omitting --via takes the board's default route.");
            Err(message)
        }
    }
}

/// The refusal of `--via probe` on `row`, a board none of whose routes is a probe.
fn no_probe_route(row: &Programming) -> String {
    format!(
        "{} has no probe route in this build, so --via probe cannot be honored.\n\n\
It is written by {}. A route that does not exist is refused here rather than attempted,\n\
because a probe attached to this board would connect and then fail at the chip.",
        row.board,
        row.programmer.description()
    )
}

/// The `--via` value that selects `route` on a board that has it as one of two.
fn selecting_word(route: Programmer) -> &'static str {
    match route {
        Programmer::Uf2Volume { .. } | Programmer::StDfu { .. } => "volume",
        Programmer::EspRomSerial { .. } => "serial-port",
        Programmer::MicrobitV1Daplink
        | Programmer::MicrobitV2Daplink
        | Programmer::Rp2350Probe { .. }
        | Programmer::Rp2040Probe { .. }
        | Programmer::StlinkOnboard { .. }
        | Programmer::EdbgOnboard { .. }
        | Programmer::SamExternalProbe { .. }
        | Programmer::StExternalProbe { .. }
        | Programmer::EspUsbJtag { .. } => "probe",
    }
}

/// Which route to write by, from everything a write names: `--via`, and the probe (`--probe`),
/// drive (`--volume`) or system bootloader (`--dfu`) it names.
///
/// **A PROBE NAMED BY ITS SERIAL NUMBER SELECTS THE PROBE ROUTE, AND NOTHING ELSE DOES WITHOUT
/// `--via`.** [`route_for`] keeps the probe route out of every default because a board in its
/// bootloader and a board wired to a probe may be two different boards. A serial number settles
/// that: it names the probe, and so the board wired to it. So on a board whose own route is its
/// bootloader drive, `--probe <serial-number>` alone writes over that probe. `LAMELLA_PROBE_SERIAL`
/// does not select it: the variable says which probe to open whenever one is opened, and it says
/// nothing about whether this write goes over a probe. `--via volume` still sends a write to the
/// drive.
///
/// A board whose own route is already a probe takes it, and the serial number says which probe. On
/// an Espressif board every route goes through the chip's own USB-Serial-JTAG controller, and
/// `--probe` names that controller: alone it takes the board's own route, the chip's JTAG where that
/// reaches the flash and the chip's ROM where it does not, and with `--via serial-port` the chip's ROM.
///
/// # Errors
/// Whatever [`route_for`] refuses for `via`; a probe named on a board with no probe route; and a
/// probe named together with `--via volume`, a drive or a system bootloader, which ask for two
/// routes. Each refusal says what to leave out.
pub fn route_for_request(
    row: &Programming,
    via: Option<&str>,
    probe: Option<&str>,
    volume: Option<&str>,
    device: Option<&str>,
) -> Result<Programmer, String> {
    let via = via.map(str::trim).filter(|via| !via.is_empty());
    if probe.is_none() {
        return route_for(row, via);
    }
    if via == Some("volume") {
        return Err(probe_with_via_volume(row));
    }
    if via.is_some() {
        return route_for(row, via);
    }
    let probe_route = if row.programmer.writes_over_a_probe() || row.programmer.esp_chip().is_some() {
        row.programmer
    } else {
        match row.alternate {
            Some(alternate) if alternate.writes_over_a_probe() => alternate,
            _ => {
                return Err(format!(
                    "{} has no probe route in this build, so the probe --probe names cannot write \
it.\n\n\
It is written by {}. Leave out --probe to write it that way.",
                    row.board,
                    row.programmer.description()
                ));
            }
        }
    };
    let other = match (volume, device) {
        (Some(_), _) => Some(("--volume", "a bootloader drive")),
        (None, Some(_)) => Some(("--dfu", "a system bootloader over USB DFU")),
        (None, None) => None,
    };
    match other {
        Some((option, names)) => Err(probe_with_another_route(row, option, names)),
        None => Ok(probe_route),
    }
}

/// What `row`'s own route writes to when that route is not a probe, and the option that names it
/// there: its bootloader drive (`--volume`) or its part's system bootloader over USB DFU (`--dfu`).
/// `None` when its own route is a probe.
fn own_route_without_a_probe(row: &Programming) -> Option<(&'static str, &'static str)> {
    match row.programmer {
        Programmer::Uf2Volume { .. } => Some(("--volume", "the bootloader drive")),
        Programmer::StDfu { .. } => Some(("--dfu", "the part's system bootloader over USB DFU")),
        _ => None,
    }
}

/// The refusal of `--probe` with `--via volume` on `row`, saying what to leave out.
fn probe_with_via_volume(row: &Programming) -> String {
    let probe_route = row.programmer.writes_over_a_probe()
        || row.alternate.is_some_and(Programmer::writes_over_a_probe);
    match own_route_without_a_probe(row) {
        Some((_, what)) if probe_route => format!(
            "--probe names a debug probe, and --via volume sends this write to {what}: two routes, \
where a write takes one.\n\n\
Leave out --via volume to write over the probe, or leave out --probe to write to {what}."
        ),
        Some((_, what)) => format!(
            "--probe names a debug probe, and --via volume sends this write to {what}: two routes, \
where a write takes one.\n\n\
{} has no probe route in this build, so leave out --probe.",
            row.board
        ),
        None if row.programmer.esp_chip().is_some() => format!(
            "--via volume asks for a bootloader drive, which {} does not have: it is written through \
the chip's own USB-Serial-JTAG controller, which --probe names.\n\n\
Leave out --via volume.",
            row.board
        ),
        None => format!(
            "--probe names a debug probe, and --via volume asks for a bootloader drive, which {} \
does not have: its own route is a probe.\n\n\
Leave out --via volume, and the write goes over the probe --probe names.",
            row.board
        ),
    }
}

/// The refusal of `--probe` with `option`, which names `names`, on `row`, a board with a probe
/// route, saying what to leave out.
fn probe_with_another_route(row: &Programming, option: &str, names: &str) -> String {
    match own_route_without_a_probe(row) {
        Some((takes, what)) if takes == option => format!(
            "--probe names a debug probe, and {option} names {names}: two routes, where a write \
takes one.\n\n\
Leave out {option} to write over the probe, or leave out --probe to write to {what}."
        ),
        _ if row.programmer.esp_chip().is_some() => format!(
            "{option} names {names}, which {} does not have: it is written through the chip's own \
USB-Serial-JTAG controller, which --probe names.\n\n\
Leave out {option}.",
            row.board
        ),
        _ => format!(
            "--probe names a debug probe, and {option} names {names}, which {} does not \
have.\n\n\
Leave out {option}, and the write goes over the probe --probe names.",
            row.board
        ),
    }
}

/// The mechanism for `board_id`, or the message explaining why there is none.
///
/// # Errors
/// An unknown board id, or one no mechanism covers. The two read differently on purpose.
pub fn programmer_for(board_id: &str) -> Result<&'static Programming, String> {
    catalog::resolve(board_id).map_err(|error| format!("lamella flash: {error}\n"))?;
    PROGRAMMING
        .iter()
        .find(|row| row.board == board_id)
        .ok_or_else(|| cannot_write(board_id))
}
/// The chip family a UF2 for `board_id` must declare, when its mechanism uses one.
///
/// **THE FAMILY BELONGS TO THE CHIP AND SO IT COMES FROM THE BOARD.** A `--format uf2` on the
/// command line cannot supply it, and a UF2 carrying the wrong one is refused by the bootloader --
/// which is the behavior worth preserving, so it is filled in from here rather than defaulted.
#[must_use]
pub fn uf2_family_for_board(board_id: &str) -> Option<u32> {
    let row = PROGRAMMING.iter().find(|row| row.board == board_id)?;
    match row.programmer {
        Programmer::Uf2Volume { family, .. } => Some(family),
        _ => None,
    }
}
/// Where the addresses end that the boot ROM of `family`'s chips takes for flash, which begin at
/// [`RP2_XIP_BASE`]. The first block of a UF2 file says which kind of image it holds, and one that lies elsewhere
/// begins a program that the boot ROM loads into RAM (RP2040 datasheet 2.8.4.2, RP2350 datasheet 5.5.2).
const fn rp2_flash_addresses_end(family: u32) -> u32 {
    if family == RP2040_UF2_FAMILY { 0x1100_0000 } else { 0x1200_0000 }
}

/// Check that a prebuilt image belongs where this write puts it.
///
/// **A FILE THAT STATES AN ADDRESS IS BELIEVED ABOUT ITS OWN ADDRESS, NOT ABOUT OURS.** Intel HEX
/// carries a base, and every write here puts an image at a fixed one; a file built for a different
/// part -- an STM32 image at `0x0800_0000`, say -- is well-formed, parses cleanly, and would be
/// written to the wrong place on a Nordic part where flash begins at zero. That is a silent bad
/// flash, so the disagreement is a refusal rather than a warning.
///
/// On a board that keeps its bootloader, an image linked for the start of flash is one that
/// replaces the bootloader, and one linked to sit behind it is one that keeps it. Each is refused
/// with the option that writes it where it was linked to run.
///
/// # Errors
/// When the artifact states a base other than the one `placement` writes it from.
pub fn check_base(
    artifact: &crate::artifact::Artifact,
    placement: &placement::Placement,
) -> Result<(), String> {
    check_stated_base(artifact.base, placement)
}

/// [`check_base`] for an image that states `stated`, or no address at all.
fn check_stated_base(stated: Option<u32>, placement: &placement::Placement) -> Result<(), String> {
    let expected = placement.base();
    let Some(stated) = stated else {
        return Ok(());
    };
    if stated == expected {
        return Ok(());
    }
    if let Some(kept) = placement.kept()
        && stated == kept.base
    {
        return Err(format!(
            "this image states it belongs at {stated:#010x}, where this board keeps the {}, and an \
             image\nkept behind the bootloader is written from {expected:#010x}. An image linked \
             to run from {stated:#010x}\nreplaces the bootloader: --replace-bootloader writes it \
             there, and the board then has no\nbootloader until one is written back.",
            kept.name
        ));
    }
    if let Some(replaced) = placement.replaced()
        && stated == replaced.end()
    {
        return Err(format!(
            "this image states it belongs at {stated:#010x}, behind the {}, and \
             --replace-bootloader writes\nfrom {expected:#010x}, over it. Without \
             --replace-bootloader it is written behind the bootloader,\nwhere it was linked to \
             run.",
            replaced.name
        ));
    }
    Err(format!(
        "this image states it belongs at {stated:#010x}, and this board is written from\n\
{expected:#010x}. It was almost certainly built for a different part -- writing it here\n\
would put the right bytes in the wrong place, which a board reports as nothing at all."
    ))
}

/// An image file, read into the bytes its route takes.
#[derive(Debug)]
pub struct Prepared {
    /// What the route's backend is handed: a UF2 for a bootloader volume, flat bytes for a probe.
    pub bytes: Vec<u8>,
    /// What the file held, for the line that reports the read: `998096 B of ELF`.
    pub read: String,
    /// The line that reports a wrap into a UF2, when the route needed one.
    pub wrapped: Option<String>,
    /// The image's second half, for the board's external flash, when it has one. The two are
    /// written together by [`write_set`], never one without the other.
    pub window: Option<WindowHalf>,
    /// The flash regions written beside the image, each its own span, by [`write_regions`].
    pub regions: Vec<region::RegionSpan>,
}

/// The half of a two-region image that belongs in a board's external flash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowHalf {
    /// Where it belongs: the base of the board's external flash window.
    pub base: u32,
    /// Its bytes, contiguous from `base`.
    pub bytes: Vec<u8>,
}

/// Read the image file at `path` into the bytes a write through `route` puts on the board `row`
/// describes, at the address `placement` gives. Nothing is opened: no probe, and no drive.
///
/// A bootloader volume is handed a `.uf2` exactly as the file holds it. Every other image, on
/// every route, is read to flat bytes at an address -- a `.bin`, Intel HEX, S-records, a linked
/// ELF flattened by physical address, or, on a route that takes no UF2, a `.uf2`'s blocks for the
/// board's chip family laid out by address -- and for a bootloader volume those bytes are then
/// wrapped into a UF2 by [`wrap_for_route`].
///
/// # Errors
/// A file that cannot be read or parsed; a `.uf2` with no whole image for the board's chip family,
/// or for a board whose own route takes no UF2; an image that states an address other than the one
/// `placement` writes it from ([`check_base`]); an RP2350 image with no boot block
/// ([`check_rp2350_stamp`]); on an Espressif chip, bytes that are no image for it
/// ([`lamella_esp_image::read::starter`]); or an image larger than the flash the board's facts state, less any
/// bootloader the write keeps in front of it and the board's stored settings behind it. A `.uf2` that a
/// bootloader loads into RAM is measured against no flash. Each is worded for a reader.
///
pub fn prepare_image(
    path: &std::path::Path,
    row: &Programming,
    route: Programmer,
    placement: &placement::Placement,
) -> Result<Prepared, String> {
    let extension = crate::artifact::classify_format(path);
    if let Some(required) = route.required_format() {
        if extension.as_deref() == Some(required.extension()) {
            let bytes =
                std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
            if let Some(family) = uf2_family_for_board(row.board)
                && let Ok(image) = lamella_flash_format::uf2::image_for_family(&bytes, family)
                && image.base() < rp2_flash_addresses_end(family)
            {
                let before = image.base().saturating_sub(placement.base());
                let length = usize::try_from(u64::from(before) + image.span()).unwrap_or(usize::MAX);
                refuse_unless_length_fits(row.board, length, placement)?;
            }
            let read = format!("{} B of {}", bytes.len(), required.description());
            return Ok(Prepared { bytes, read, wrapped: None, window: None, regions: Vec::new() });
        }
    }
    if let Some(chip) = route.esp_chip()
        && let Some(flash) = route.esp_flash()
        && extension.as_deref() == Some("elf")
    {
        return esp_boot_image(path, row, chip, flash, placement);
    }
    let external = external_flash_for(row, route);
    let (artifact, window) = match external {
        _ if extension.as_deref() == Some("uf2") => (uf2_image(path, row, placement)?, None),
        Some(flash) => crate::artifact::read_regions(
            path,
            flash.window..flash.window.saturating_add(flash.largest()),
        )?,
        None => (crate::artifact::read(path)?, None),
    };
    check_base(&artifact, placement)?;
    let behind_a_bootloader = match route.esp_chip() {
        Some(chip) => {
            let (starter, _) = lamella_esp_image::read::starter(chip, &artifact.bytes)
                .map_err(|why| format!("{}: {why}, so nothing was written.", path.display()))?;
            starter != lamella_esp_image::read::Starter::Rom
        }
        None => false,
    };
    let chip = catalog::load_board(row.board).map(|board| board.family);
    check_rp2350_stamp(&artifact.bytes, chip.as_deref())?;
    let window = match (window, external) {
        (Some(half), Some(flash)) => Some(window_half(row.board, half, flash)?),
        _ => None,
    };
    refuse_unless_it_fits(row.board, &artifact.bytes, placement).map_err(|mut message| {
        if extension.as_deref() == Some("elf") {
            message.push_str(
                "\nA linked ELF is written from its lowest loadable address to its highest, so a \
                 segment placed outside\nflash -- initialized data given a load address in RAM, \
                 most often -- stretches the image across the gap.",
            );
        }
        message
    })?;
    let read = match &window {
        Some(half) => format!(
            "{} B of {} for the part's flash and {} B for its external flash",
            artifact.bytes.len(),
            artifact.format,
            half.bytes.len()
        ),
        None if behind_a_bootloader => {
            format!("{} B of {} (a program that a bootloader starts)", artifact.bytes.len(), artifact.format)
        }
        None => format!("{} B of {}", artifact.bytes.len(), artifact.format),
    };
    Ok(match wrap_for_route(route, &artifact.bytes) {
        Some((bytes, line)) => Prepared { bytes, read, wrapped: Some(line), window, regions: Vec::new() },
        None => Prepared { bytes: artifact.bytes, read, wrapped: None, window, regions: Vec::new() },
    })
}

/// The linked program at `path`, laid out to run in place from `flash`, the flash of `row`'s board,
/// as `chip` starts such a program: by its ROM's direct boot, or behind the first stage its row
/// holds. It is written at the flash offset `placement` gives.
///
/// # Errors
/// A file that cannot be read, a program that breaks a rule of the image (each refusal names the
/// rule, and the file that a program for a bootloader is written from), an image the ROM would boot
/// from another offset, and one larger than the board's flash.
fn esp_boot_image(
    path: &std::path::Path,
    row: &Programming,
    chip: &'static lamella_esp_chip::EspChip,
    flash: lamella_esp_image::FlashSettings,
    placement: &placement::Placement,
) -> Result<Prepared, String> {
    let elf = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let image = lamella_esp_image::build(chip, &elf, lamella_esp_image::Form::InPlace(flash))
        .map_err(|why| {
            format!(
                "{} does not lay out as an image the {} boots: {why}.\nA program that a bootloader starts, such as an \
                 ESP-IDF project's, is written from its .bin file, not from its .elf.",
                path.display(),
                chip.name
            )
        })?;
    if image.flash_offset != placement.base() {
        return Err(format!(
            "the {} boots its image from flash offset {:#x}, and this write puts an image at {:#x}.",
            chip.name,
            image.flash_offset,
            placement.base()
        ));
    }
    refuse_unless_it_fits(row.board, &image.bytes, placement)?;
    let behind_a_first_stage = chip.boot.is_some_and(|boot| boot.direct_boot.is_none() && boot.first_stage.is_some());
    let read = if behind_a_first_stage {
        format!("{} B of ELF, laid out behind the {}'s first stage", image.bytes.len(), chip.name)
    } else {
        format!("{} B of ELF, laid out as the {}'s direct-boot image", image.bytes.len(), chip.name)
    };
    Ok(Prepared { bytes: image.bytes, read, wrapped: None, window: None, regions: Vec::new() })
}

/// The region files `files`, read for a write through `route` to `row`'s board beside `image`, the
/// image [`prepare_image`] read for the same write when there is one: each checked against its record
/// and placed where the board's facts keep a flash region, in order of address. Nothing is opened.
///
/// # Errors
/// A route that writes no region; every refusal of [`region::read_region`]; two regions that overlap;
/// and a region the image's own span reaches. Each names what it found.
pub fn prepare_regions(
    files: &[std::path::PathBuf],
    row: &Programming,
    route: Programmer,
    placement: &placement::Placement,
    image: Option<&Prepared>,
) -> Result<Vec<region::RegionFile>, String> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    if !route.writes_regions() {
        return Err(format!(
            "a flash region is written only through an RP2350's probe or its BOOTSEL drive, or through an \
             Espressif chip's ROM, and this write to {} goes through {}, so nothing was written.",
            row.board,
            route.description()
        ));
    }
    let base = route.regions_from()?;
    let mut read = files
        .iter()
        .map(|file| region::read_region(file, row.board, base))
        .collect::<Result<Vec<_>, _>>()?;
    read.sort_by_key(|file| file.span.base);
    let end_of = |span: &region::RegionSpan| u64::from(span.base) + span.bytes.len() as u64;
    if let Some(pair) = read.windows(2).find(|pair| end_of(&pair[0].span) > u64::from(pair[1].span.base)) {
        let (low, high) = (&pair[0].span, &pair[1].span);
        return Err(format!(
            "{} lies from {:#010x} to {:#010x} and {} from {:#010x}, so the two overlap and nothing was written.",
            low.name,
            low.base,
            end_of(low),
            high.name,
            high.base
        ));
    }
    if let Some(prepared) = image
        && !goes_into_a_partition(prepared, route)
    {
        let (base, length) = image_span(prepared, route, placement)?;
        let end = u64::from(base) + length;
        if let Some(file) = read.iter().find(|file| u64::from(file.span.base) < end && u64::from(base) < end_of(&file.span)) {
            return Err(format!(
                "the image runs from {base:#010x} to {end:#010x}, over {} from {:#010x} to {:#010x}, so nothing was \
                 written.",
                file.span.name,
                file.span.base,
                end_of(&file.span)
            ));
        }
    }
    Ok(read)
}

/// Whether `prepared` is a program that an Espressif board's bootloader starts. Its place is read from the board's flash,
/// so the write compares it with the regions.
fn goes_into_a_partition(prepared: &Prepared, route: Programmer) -> bool {
    use lamella_esp_image::read::{starter, Starter};
    route.esp_chip().is_some_and(|chip| starter(chip, &prepared.bytes).is_ok_and(|(starter, _)| starter != Starter::Rom))
}

/// Where an image `prepared` for `route` starts, and how many bytes it spans: the blocks of a UF2 for
/// the route's chip family, or the flat bytes from where `placement` writes them.
///
/// # Errors
/// A UF2 that holds no whole image for the family, which nothing else checks on a drive route.
fn image_span(prepared: &Prepared, route: Programmer, placement: &placement::Placement) -> Result<(u32, u64), String> {
    match route.required_format() {
        Some(crate::artifact::Format::Uf2 { family }) => {
            let held = lamella_flash_format::uf2::image_for_family(&prepared.bytes, family)
                .map_err(|why| format!("the image's UF2 holds no image a region can be placed beside: {why}"))?;
            Ok((held.base(), held.span()))
        }
        _ => Ok((placement.base(), prepared.bytes.len() as u64)),
    }
}

/// The image the UF2 file at `path` holds for `row`'s board, for a route that takes flat bytes:
/// the payloads of its blocks for the board's chip family, at the addresses they state, with
/// erased flash between them, as the board's own bootloader would have written them from its drive.
///
/// # Errors
/// A board whose own route takes no UF2, so has no chip family to check the file against, refused
/// before the file is read; a file that is not a UF2 or holds no whole image for that family
/// ([`lamella_flash_format::uf2::ReadError`]); and an image that starts anywhere but where
/// `placement` writes from, or is longer than the board's flash -- both refused before the image is
/// laid out, so blocks that lie far apart take no memory for the gap between them.
///
fn uf2_image(
    path: &std::path::Path,
    row: &Programming,
    placement: &placement::Placement,
) -> Result<crate::artifact::Artifact, String> {
    let Some(family) = uf2_family_for_board(row.board) else {
        return Err(format!(
            "{}: a UF2 is for a board with a UF2 bootloader, and {} has none, so no chip family \
             says which\nof the file's blocks to take. Build the image as `--format hex` or `bin`.",
            path.display(),
            row.board
        ));
    };
    let file = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let image = lamella_flash_format::uf2::image_for_family(&file, family)
        .map_err(|why| format!("{}: {why}.", path.display()))?;
    check_stated_base(Some(image.base()), placement)?;
    let length = usize::try_from(image.span()).unwrap_or(usize::MAX);
    refuse_unless_length_fits(row.board, length, placement)?;
    Ok(crate::artifact::Artifact {
        bytes: image.to_bytes(),
        base: Some(image.base()),
        format: "UF2",
    })
}

/// The external flash `route` writes on `row`'s board, beside the part's own: the board's on-board
/// ST-LINK route, on a board that carries one.
#[must_use]
pub fn external_flash_for(row: &Programming, route: Programmer) -> Option<&'static external::ExternalFlash> {
    match route {
        Programmer::StlinkOnboard { family: StFamily::F7, .. } => external::for_board(row.board),
        _ => None,
    }
}

/// The window's half of an image, checked against `flash`: it must start at the window's base and
/// fit the smallest part the board allows.
fn window_half(
    board: &str,
    half: crate::artifact::Artifact,
    flash: &external::ExternalFlash,
) -> Result<WindowHalf, String> {
    let stated = half.base.unwrap_or(flash.window);
    if stated != flash.window {
        return Err(format!(
            "the image's external flash half starts at {stated:#010x}, and {board}'s external flash is \
             written from {:#010x}, where the window begins.",
            flash.window
        ));
    }
    let room = flash.parts.iter().map(|part| part.size).min().unwrap_or(0);
    let length = u32::try_from(half.bytes.len()).unwrap_or(u32::MAX);
    if length > room {
        return Err(format!(
            "the image's external flash half is {length} B, and {board}'s external flash holds {room} B \
             -- {} B too many.",
            length - room
        ));
    }
    Ok(WindowHalf { base: flash.window, bytes: half.bytes })
}

/// `image` wrapped into a UF2 for `route`, with the line that reports the wrap -- or `None` when
/// the route takes the bytes as they stand.
///
/// A bootloader volume takes a UF2, so a flat image is wrapped at the route's flash base with the
/// family id its bootloader checks. An image that is already a UF2 is not wrapped again, and every
/// other route takes flat bytes.
///
#[must_use]
pub fn wrap_for_route(route: Programmer, image: &[u8]) -> Option<(Vec<u8>, String)> {
    let Programmer::Uf2Volume { family, base } = route else {
        return None;
    };
    if is_uf2(image) {
        return None;
    }
    let wrapped = crate::artifact::Format::Uf2 { family }.render(image, base);
    let line = format!("wrapped {} B as UF2 at {base:#010x} (family {family:#010x})", image.len());
    Some((wrapped, line))
}

/// Refuse a flat image larger than the flash `board`'s facts state, less any bootloader
/// `placement` keeps in front of it, naming both sizes. A board that states no flash size is not
/// refused, because there is nothing to compare against.
///
/// **EVERY VERB THAT PRODUCES OR WRITES AN IMAGE FOR A BOARD ASKS THIS**, so an image `build`
/// writes to a file, `deploy` writes to a chip and `flash` writes from a file fits or does not by
/// one rule.
///
/// # Errors
/// An image that does not fit, or a board the catalog does not know.
///
pub fn refuse_unless_it_fits(
    board: &str,
    image: &[u8],
    placement: &placement::Placement,
) -> Result<(), String> {
    refuse_unless_length_fits(board, image.len(), placement)
}

/// The bytes of flash `board` has for an image written at `placement`: the flash its facts state, less
/// any bootloader the placement keeps in front of the image and the board's stored settings behind it.
/// `None` for a board that states no flash size, which [`refuse_unless_it_fits`] does not refuse either.
///
/// A build asks this before it links, so that an image too large for the board is refused by the build,
/// which can say what takes the room. The two agree: an image of exactly this many bytes is written, and
/// one byte more is refused.
///
/// # Errors
/// A board the catalog does not know.
pub fn image_room(board: &str, placement: &placement::Placement) -> Result<Option<u32>, String> {
    let (table, part) = catalog::resolve(board)?;
    let verdict = lamella_bsp_gen::fit::fit(&table, &part, 0);
    if matches!(verdict.flash_fit, lamella_bsp_gen::fit::Fit::Unknown { .. }) {
        return Ok(None);
    }
    let kept = i64::from(kept_in_front(board, placement)) + stored_at_the_end(&table, &verdict.flash);
    let room = verdict.flash.bytes.saturating_sub(kept).max(0);
    Ok(Some(u32::try_from(room).unwrap_or(u32::MAX)))
}

/// The bytes of flash in front of an image that `placement` puts on `board`: a bootloader that the write
/// keeps, or, on an Espressif chip, what lies before the offset that its ROM boots an image from.
fn kept_in_front(board: &str, placement: &placement::Placement) -> u32 {
    let by_offset = programmer_for(board).is_ok_and(|row| row.programmer.esp_chip().is_some());
    if by_offset { placement.base() } else { placement.kept_bytes() }
}

/// The bytes at the end of the flash `flash` that hold the stored settings of the board `table`, the network
/// that it joins (`[stored_settings]`). Nothing brings them back once an image has erased them. 0 for a board
/// that stores none, and for settings that lie in another memory than the one the image goes to.
fn stored_at_the_end(
    table: &lamella_bsp_gen::strata::BoardTable,
    flash: &lamella_bsp_gen::fit::Budget,
) -> i64 {
    let lamella_bsp_gen::fit::BudgetSource::Board { region } = &flash.source else {
        return 0;
    };
    match &table.stored_settings {
        Some(settings) if settings.memory == *region => flash.bytes.saturating_sub(settings.offset).max(0),
        _ => 0,
    }
}

/// [`refuse_unless_it_fits`] for an image `length` bytes long, which need not be laid out yet.
fn refuse_unless_length_fits(
    board: &str,
    length: usize,
    placement: &placement::Placement,
) -> Result<(), String> {
    let (table, part) = catalog::resolve(board)?;
    let kept = usize::try_from(kept_in_front(board, placement)).unwrap_or(usize::MAX);
    let stored = stored_at_the_end(&table, &lamella_bsp_gen::fit::fit(&table, &part, 0).flash);
    let counted = i64::try_from(length.saturating_add(kept)).unwrap_or(i64::MAX).saturating_add(stored);
    let verdict = lamella_bsp_gen::fit::fit(&table, &part, counted);
    let lamella_bsp_gen::fit::Fit::Exceeds { over } = verdict.flash_fit else {
        return Ok(());
    };
    let source = match &verdict.flash.source {
        lamella_bsp_gen::fit::BudgetSource::Board { region } => format!("board region '{region}'"),
        lamella_bsp_gen::fit::BudgetSource::Part => format!("part {}", verdict.part),
    };
    let base = placement.base();
    let end = u64::from(base).saturating_add(u64::try_from(length).unwrap_or(u64::MAX));
    let kept_by = match placement.kept() {
        Some(bootloader) => format!(", {} B of it kept for the {}", bootloader.size, bootloader.name),
        None if kept > 0 => format!(", {kept} B of it before the place its ROM boots an image from"),
        None => String::new(),
    };
    let stored_by = match stored {
        0 => String::new(),
        _ => format!(", {stored} B of it kept at the end for the board's stored settings"),
    };
    Err(format!(
        "this image is {length} B, from {base:#010x} to {end:#010x}, and {board} has {} B of flash \
         ({source}){kept_by}{stored_by} -- {over} B too many.",
        verdict.flash.bytes
    ))
}
/// Write `image` through `programmer`, at the address `placement` gives, with no restriction on
/// which part.
///
/// The shape a front end uses when the human running it IS the permission -- somebody typing
/// `lamella flash` has already decided. A server acting for an agent wants
/// [`write_scoped`] instead.
///
/// `say` takes the lines a route says as it writes, each step as it starts. **NOTHING HERE WRITES
/// TO STANDARD OUTPUT**, which belongs to the caller: a program's own output under `lamella run`,
/// and a protocol's frames under a server.
///
/// # Errors
/// Anything that stops a write, already worded for a reader.
pub fn write(
    programmer: Programmer,
    placement: &placement::Placement,
    image: &[u8],
    probe: Option<&str>,
    say: &mut dyn FnMut(&str),
) -> Result<lamella_flash_backend::Report, String> {
    write_with(programmer, placement, image, probe, &lamella_flash_backend::Allow::Any, say)
}

/// Write `image` through `programmer`, at the address `placement` gives, permitting only the parts
/// `allow` names.
///
/// **THE PERMISSION IS THE CONTRACT'S TO ENFORCE, NOT THIS FUNCTION'S**, which is why it is handed
/// straight through: it has to be checked after the part identifies itself and before anything is
/// erased, and only `lamella_flash_backend::flash` is in that position. `say` is [`write`]'s.
///
/// # Errors
/// Anything that stops a write, already worded for a reader.
pub fn write_scoped(
    programmer: Programmer,
    placement: &placement::Placement,
    image: &[u8],
    selector: Option<&str>,
    allow: &lamella_flash_backend::Allow,
    say: &mut dyn FnMut(&str),
) -> Result<lamella_flash_backend::Report, String> {
    write_with(programmer, placement, image, selector, allow, say)
}

/// What a refusal to find a system bootloader tells its reader.
const ENTER_THE_SYSTEM_BOOTLOADER: &str = "An STM32 answers over USB DFU only while its system \
bootloader runs, which it does after a reset with the part's boot pin held high; AN2606 gives the \
pattern each series follows.";

/// Opens the probe a SAM route writes through, enters SWD, and brings memory access up.
///
/// **ONE OPENING FOR EVERYTHING DONE THROUGH A SAM ROUTE**, so a write and a read of the part's
/// user row reach the same board by the same ladder.
///
/// # Errors
/// A route that is not a probe route to a SAM part, a probe that cannot be chosen or opened, and a
/// part that does not answer. Each is worded for a reader.
fn open_sam_route(
    programmer: Programmer,
    probe: Option<&str>,
) -> Result<impl lamella_probe_core::TargetAccess, String> {
    use lamella_probe_core::TargetAccess as _;

    let (session, through) = match programmer {
        Programmer::EdbgOnboard { .. } => {
            let (vid, pid) = programmer
                .usb_identity()
                .ok_or_else(|| "this mechanism has no probe to open".to_owned())?;
            let serial = lamella_probe::resolve_serial(vid, pid, probe)
                .map_err(|why| nothing_written(format!("{why}")))?;
            let session = lamella_probe::open(&lamella_probe::Selector::by_serial(&serial))
                .map_err(|why| nothing_written(format!("{why}")))?;
            (session, "the board's EDBG")
        }
        Programmer::SamExternalProbe { .. } => {
            let selector = lamella_probe::Selector::named_or_environment(probe);
            let session = lamella_probe::open(&selector)
                .map_err(|why| nothing_written(describe_probe_choice(&why, &selector, probe, programmer)))?;
            (session, "the attached probe")
        }
        _ => {
            return Err(format!(
                "{} does not reach a SAM part through a probe",
                programmer.description()
            ));
        }
    };
    let mut dap = lamella_probe_core::ArmDap::new(session.into_dap());
    dap.connect()
        .map_err(|why| format!("entering SWD through {through}: {why}"))?;
    dap.init_mem()
        .map_err(|why| format!("opening memory access through {through}: {why}"))?;
    Ok(dap)
}

fn write_with(
    programmer: Programmer,
    placement: &placement::Placement,
    image: &[u8],
    probe: Option<&str>,
    allow: &lamella_flash_backend::Allow,
    say: &mut dyn FnMut(&str),
) -> Result<lamella_flash_backend::Report, String> {
    let image = lamella_flash_backend::Image {
        bytes: image,
        base: placement.base(),
    };

    let (idcode, what) = match programmer {
        Programmer::MicrobitV1Daplink => (lamella_cmsis_dap_nrf::NRF51_IDCODE, NRF51_SETTLES),
        Programmer::MicrobitV2Daplink => (lamella_cmsis_dap_nrf::NRF52_IDCODE, NRF52_SETTLES),
        Programmer::Uf2Volume { family, base } => {
            let mut backend = crate::backends::Uf2Volume::new(probe, base, family);
            return lamella_flash_backend::flash(
                &mut backend,
                &image,
                lamella_flash_backend::VerifyPolicy::ReadBack,
                allow,
            )
            .map_err(|why| why.to_string());
        }
        Programmer::Rp2350Probe { base, block_erase } => {
            use lamella_cmsis_dap_rp2350::Erase;

            let erase = if block_erase { Erase::Blocks } else { Erase::Sectors };
            let selector = lamella_probe::Selector::named_or_environment(probe);
            let image = lamella_flash_backend::Image {
                bytes: image.bytes,
                base,
            };
            return crate::backends::write_rp2350(
                |clock_hz, earlier, say| {
                    let (dap, idcode) = open_rp2350(&selector, probe, programmer, clock_hz)?;
                    let mut backend = crate::backends::Rp2350Probe::new(dap, idcode, RP2350_SETTLES)
                        .erasing(erase)
                        .remembering(earlier.clone())
                        .saying(&mut *say);
                    let written = lamella_flash_backend::flash(
                        &mut backend,
                        &image,
                        lamella_flash_backend::VerifyPolicy::ReadBack,
                        allow,
                    );
                    *earlier = backend.remembered();
                    written.map_err(|why| crate::backends::rp2350_failure(why, clock_hz))
                },
                say,
            );
        }
        Programmer::EdbgOnboard { family, .. } | Programmer::SamExternalProbe { family } => {
            let dap = open_sam_route(programmer, probe)?;
            let mut backend = crate::backends::SamProbe::new(dap, family, programmer.description())
                .placed(placement);
            return lamella_flash_backend::flash(
                &mut backend,
                &image,
                lamella_flash_backend::VerifyPolicy::ReadBack,
                allow,
            )
            .map_err(|why| why.to_string());
        }
        Programmer::StExternalProbe { family } => {
            use lamella_probe_core::TargetAccess as _;

            let selector = lamella_probe::Selector::named_or_environment(probe);
            if let Some(serial) = selector.serial.as_deref() {
                if let ExternalProbe::StLink { product_id } =
                    external_probe_for(serial, &attached_usb_devices())?
                {
                    return write_through_stlink(
                        || {
                            lamella_stlink::StLink::open(product_id, Some(serial))
                                .map_err(|why| nothing_written(describe_stlink_choice(why)))
                        },
                        family,
                        &image,
                        allow,
                        "the attached ST-LINK",
                        say,
                    );
                }
            }
            let session = lamella_probe::open(&selector)
                .map_err(|why| nothing_written(describe_probe_choice(&why, &selector, probe, programmer)))?;
            let mut dap = lamella_probe_core::ArmDap::new(session.into_dap());
            if family.plan().attach_under_reset {
                attach_under_reset(&mut dap, family.plan().low_power_debug).map_err(|why| {
                    format!("attaching to the board under reset through the attached probe: {why}")
                })?;
            } else {
                dap.connect()
                    .map_err(|why| format!("entering SWD through the attached probe: {why}"))?;
            }
            dap.init_mem()
                .map_err(|why| format!("opening memory access through the attached probe: {why}"))?;
            let mut backend = crate::backends::StProbe::new(dap, family.plan()).saying(&mut *say);
            return lamella_flash_backend::flash(
                &mut backend,
                &image,
                lamella_flash_backend::VerifyPolicy::ReadBack,
                allow,
            )
            .map_err(|why| why.to_string());
        }
        Programmer::StDfu { family } => {
            let bootloader = family.system_bootloader().ok_or_else(|| {
                format!("{} has no system bootloader this build writes through", family.name())
            })?;
            let attached = lamella_usbbulk::enumerate_class(crate::dfu::DFU_MODE)
                .map_err(|why| format!("listing the attached USB DFU interfaces: {why}"))?;
            let device = crate::dfu::choose_device(&attached, lamella_stlink::ST_VENDOR_ID, probe)
                .map_err(|why| format!("{why}\n\n{ENTER_THE_SYSTEM_BOOTLOADER}"))?;
            let interface = lamella_usbbulk::ControlInterface::open(
                device.vendor_id,
                device.product_id,
                device.serial_number.as_deref(),
                crate::dfu::DFU_MODE,
            )
            .map_err(|why| format!("opening the bootloader's DFU interface: {why}"))?;
            let mut pipe = crate::dfu::UsbPipe::new(interface);
            let configuration = pipe
                .configuration()
                .map_err(|why| format!("reading the bootloader's configuration: {why}"))?;
            let functional = crate::dfu::FunctionalDescriptor::find(&configuration)
                .map_err(|why| why.to_string())?;
            if !functional.can_download || !functional.can_upload {
                return Err(format!(
                    "the bootloader's functional descriptor states download {} and upload {}, and a \
                     write here needs both",
                    functional.can_download, functional.can_upload
                ));
            }
            let dfu = crate::dfu::DfuSe::new(pipe, functional.transfer_size);
            let mut backend = crate::backends::StDfu::new(dfu, family.plan(), bootloader);
            return lamella_flash_backend::flash(
                &mut backend,
                &image,
                lamella_flash_backend::VerifyPolicy::ReadBack,
                allow,
            )
            .map_err(|why| why.to_string());
        }
        Programmer::EspRomSerial { chip, flash: board_flash } => {
            let mut backend = open_esp_rom(chip, board_flash, probe)?.saying(&mut *say);
            return backend.write(image.bytes, placement.stated(), allow).map_err(|why| why.to_string());
        }
        Programmer::EspUsbJtag { chip, flash: board_flash } => {
            let (boot, flash) = crate::esp::jtag_route_facts(chip).map_err(nothing_written)?;
            let (target, mac, revision) = crate::esp::open_usb_jtag(probe, chip, flash)?;
            let mut backend = crate::esp::EspJtag::new(target, chip, boot, board_flash.size.bytes(), Some(mac));
            return backend
                .write(image.bytes, placement.stated(), revision, allow, say)
                .map_err(|why| why.to_string());
        }
        Programmer::Rp2040Probe { base } => {
            let selector = lamella_probe::Selector::named_or_environment(probe);
            let session = lamella_probe::open(&selector)
                .map_err(|why| nothing_written(describe_probe_choice(&why, &selector, probe, programmer)))?;
            let mut dap = lamella_probe_core::ArmDap::new(session.into_dap());
            let idcode = lamella_cmsis_dap_rp2040::connect(&mut dap)
                .map_err(|why| format!("connecting to the RP2040: {why}"))?;
            let mut backend =
                crate::backends::Rp2040Probe::new(dap, idcode, RP2040_SETTLES).saying(&mut *say);
            return lamella_flash_backend::flash(
                &mut backend,
                &lamella_flash_backend::Image {
                    bytes: image.bytes,
                    base,
                },
                lamella_flash_backend::VerifyPolicy::ReadBack,
                allow,
            )
            .map_err(|why| why.to_string());
        }
        Programmer::StlinkOnboard { family, probe_id } => {
            return write_through_stlink(
                || lamella_stlink::StLink::open(probe_id, probe).map_err(|why| nothing_written(describe_stlink_choice(why))),
                family,
                &image,
                allow,
                "the board's ST-LINK",
                say,
            );
        }
    };

    let (vid, pid) = programmer
        .usb_identity()
        .ok_or_else(|| "this mechanism has no probe to open".to_owned())?;
    let serial =
        lamella_probe::resolve_serial(vid, pid, probe).map_err(|why| nothing_written(format!("{why}")))?;
    let session = lamella_probe::open(&lamella_probe::Selector::by_serial(&serial))
        .map_err(|why| nothing_written(format!("{why}")))?;
    let target = lamella_probe_core::ArmDap::new(session.into_dap());
    let mut backend = crate::backends::MicrobitDaplink::new(target, idcode, what);

    lamella_flash_backend::flash(
        &mut backend,
        &image,
        lamella_flash_backend::VerifyPolicy::ReadBack,
        allow,
    )
    .map_err(|why| why.to_string())
}

/// The route through the ROM of `chip`, on a board whose flash is `flash`: the port found by the chip's MAC address, the
/// named serial, else LAMELLA_PROBE_SERIAL, else the only such port.
///
/// # Errors
/// A chip whose row of the chip table lacks what the route needs, refused before the port is opened, and a port that is
/// not found or does not open.
fn open_esp_rom<'s>(
    chip: &'static lamella_esp_chip::EspChip,
    flash: lamella_esp_image::FlashSettings,
    probe: Option<&str>,
) -> Result<crate::esp::EspRomSerial<'s, lamella_esp_serial_host::NativePort>, String> {
    let facts = crate::esp::serial_route_facts(chip).map_err(nothing_written)?;
    let (port, mac) = crate::esp::open_serial_port(probe)?;
    let flash = lamella_esp_serial::FlashParams::serial_nor(flash.size.bytes());
    Ok(crate::esp::EspRomSerial::new(port, chip, facts, lamella_esp_serial::Connector::ChipUsbSerial, flash, Some(mac)))
}

/// An attach that holds the core in reset, as a route's family plan asks for one: see
/// [`Programmer::under_reset`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnderReset {
    /// The low-power debug bits set while the core is held, for a family whose firmware can sleep
    /// out of a debugger's reach.
    pub low_power_debug: Option<lamella_stlink::LowPowerDebug>,
}

/// Attach to a target held in reset and leave its core halted at the reset vector, through any probe
/// that speaks [`TargetAccess`](lamella_probe_core::TargetAccess): hold reset, bring up SWD and memory
/// access, then [`lamella_stlink::attach_held_in_reset`] -- the known answer, `low_power_debug`'s
/// bits, the reset vector catch, the release and the halt.
///
/// # Errors
/// Any step the probe or the target refuses. **Every one of them leaves the line released**: the
/// reset is held by a [`lamella_stlink::HeldInReset`], which releases it on every way out, so a part
/// whose debug port does not answer while it is held is not left held.
pub fn attach_under_reset<T>(
    target: &mut T,
    low_power_debug: Option<lamella_stlink::LowPowerDebug>,
) -> Result<(), lamella_probe_core::ProbeError>
where
    T: lamella_probe_core::TargetAccess + lamella_probe_core::CoreMemory,
{
    const SETTLE: std::time::Duration = std::time::Duration::from_millis(50);
    let mut held = lamella_stlink::HeldInReset::assert(target)?;
    std::thread::sleep(SETTLE);
    lamella_probe_core::TargetAccess::connect(held.core())?;
    lamella_probe_core::TargetAccess::init_mem(held.core())?;
    lamella_stlink::attach_held_in_reset(held, low_power_debug)
}

/// Write a two-region image as one matched set: `image` where the board's part boots from, at the
/// address `placement` gives, and `window` in the board's external flash, permitting only the parts
/// `allow` names.
///
/// **WHEREVER IT STOPS, IT LEAVES THE OLD SET UNTOUCHED, A PART THAT CANNOT START, OR THE WHOLE NEW
/// SET**, in the order [`lamella_flash_backend::flash_set`] states, through one attach of the
/// board's own ST-LINK: both parts identified before either is erased, the boot half erased first,
/// the window's half written whole, then the boot half with its vector last, and both read back
/// before the part is released. `say` is [`write`]'s.
///
/// # Errors
/// A route or board with no external flash this build writes, or anything that stops the write,
/// already worded for a reader.
pub fn write_set(
    programmer: Programmer,
    board: &str,
    placement: &placement::Placement,
    image: &[u8],
    window: &WindowHalf,
    probe: Option<&str>,
    allow: &lamella_flash_backend::Allow,
    say: &mut dyn FnMut(&str),
) -> Result<lamella_flash_backend::SetReport, String> {
    let Programmer::StlinkOnboard { family, probe_id } = programmer else {
        return Err(format!(
            "{board}'s image has a half for its external flash, and {} does not write one -- only \
             the board's own ST-LINK does. Nothing was written.",
            programmer.description()
        ));
    };
    let Some(flash) = external::for_board(board) else {
        return Err(format!(
            "the image has a half for an external flash at {:#010x}, and {board} has none this build \
             writes. Nothing was written.",
            window.base
        ));
    };
    let stlink = attach_stlink(
        || lamella_stlink::StLink::open(probe_id, probe).map_err(|why| nothing_written(describe_stlink_choice(why))),
        family,
        "the board's ST-LINK",
    )?;
    let mut backend = crate::backends::StProbe::new(stlink, family.plan()).with_window(flash).saying(say);
    lamella_flash_backend::flash_set(
        &mut backend,
        &lamella_flash_backend::Image { bytes: image, base: placement.base() },
        &lamella_flash_backend::Image { bytes: &window.bytes, base: window.base },
        lamella_flash_backend::VerifyPolicy::ReadBack,
        allow,
    )
    .map_err(|why| why.to_string())
}

/// Write `image`, when there is one, and each of `regions` through `programmer`, every one its own
/// span: the image at the address `placement` gives, each region where its record places it, and
/// nothing between them. Each span the flash already holds is left as it is. A region's directory,
/// its first [`region::RegionSpan::header`] bytes, is erased before the rest of the region and
/// programmed after it. `allow` and `say` are [`write_set`]'s.
///
/// An RP2350's probe route writes the regions and then the image in one session. Its drive route
/// writes the regions through the boot ROM's PICOBOOT interface and then copies the image's UF2, which
/// `image` is on that route; when PICOBOOT cannot be opened, the regions ride that UF2 instead. The route through an
/// Espressif chip's ROM writes the regions and then the image in one visit of the ROM's loader, and refuses a region
/// that would cover a partition of the board's own partition table.
///
/// # Errors
/// A route that writes no region, or anything that stops the write, already worded for a reader.
#[allow(clippy::too_many_arguments)]
pub fn write_regions(
    programmer: Programmer,
    board: &str,
    placement: &placement::Placement,
    image: Option<&[u8]>,
    regions: &[region::RegionSpan],
    probe: Option<&str>,
    allow: &lamella_flash_backend::Allow,
    say: &mut dyn FnMut(&str),
) -> Result<region::RegionsReport, String> {
    if let (Programmer::Rp2350Probe { base, block_erase }, [_, ..]) = (programmer, regions) {
        let route = Rp2350Route { programmer, base, block_erase };
        return write_rp2350_regions(route, board, image, regions, probe, allow, say);
    }
    match (image, regions) {
        (Some(image), []) => {
            let report = write_scoped(programmer, placement, image, probe, allow, say)?;
            Ok(region::RegionsReport { image: Some(report), part: None, regions: Vec::new() })
        }
        (None, []) => Err(String::from("there is nothing to write: no image and no region.")),
        (_, [_, ..]) if matches!(programmer, Programmer::Uf2Volume { family: RP2350_UF2_FAMILY, .. }) => {
            let mut attached = bootsel_regions::Attached { programmer, placement, volume: probe, allow };
            bootsel_regions::write(&mut attached, image, regions, RP2350_UF2_FAMILY, say)
        }
        (_, [_, ..]) if let Programmer::EspRomSerial { chip, flash } = programmer => {
            let mut backend = open_esp_rom(chip, flash, probe)?.saying(say);
            backend.write_regions(image, placement.stated(), regions, allow).map_err(|why| why.to_string())
        }
        (_, [first, ..]) => Err(format!(
            "this build writes no flash region to {board} through {}, so {} was not written. Nothing was \
             written.",
            programmer.description(),
            first.name
        )),
    }
}

/// The RP2350 probe route a write of regions goes through: the route itself, where it writes an
/// image from, and whether the board's flash takes the 64 KiB block erase.
#[derive(Clone, Copy, Debug)]
struct Rp2350Route {
    programmer: Programmer,
    base: u32,
    block_erase: bool,
}

/// Which piece of a write a span carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Piece {
    /// The region at this index of the write's regions.
    Region(usize),
    /// The image.
    Image,
}

/// The order an RP2350 probe write takes its pieces in: every region by its base, then the image.
/// A write cut short while it writes the regions leaves the image as it was.
fn rp2350_order(image: Option<&[u8]>, regions: &[region::RegionSpan]) -> Vec<Piece> {
    let mut order: Vec<Piece> = (0..regions.len()).map(Piece::Region).collect();
    order.sort_by_key(|piece| match *piece {
        Piece::Region(index) => regions[index].base,
        Piece::Image => u32::MAX,
    });
    if image.is_some() {
        order.push(Piece::Image);
    }
    order
}

/// `order`'s pieces as the spans the part routine writes, at offsets from the start of the flash:
/// the image from `base`, and each region from its own base.
///
/// # Errors
/// A piece placed below the start of the flash's window, worded for a reader.
fn rp2350_spans<'a>(
    base: u32,
    image: Option<&'a [u8]>,
    regions: &'a [region::RegionSpan],
    order: &[Piece],
) -> Result<Vec<lamella_cmsis_dap_rp2350::Span<'a>>, String> {
    use lamella_cmsis_dap_rp2350::{Span, XIP_BASE};

    order
        .iter()
        .map(|piece| {
            let (name, address, bytes, header) = match *piece {
                Piece::Region(index) => {
                    let region = &regions[index];
                    (region.name.as_str(), region.base, region.bytes.as_slice(), region.header)
                }
                Piece::Image => ("the image", base, image.unwrap_or(&[]), 0),
            };
            let offset = address.checked_sub(XIP_BASE).ok_or_else(|| {
                format!(
                    "{name} belongs at {address:#010x}, below {XIP_BASE:#010x}, where the RP2350's flash \
                     window begins. Nothing was written."
                )
            })?;
            Ok(Span { offset, bytes, header })
        })
        .collect()
}

/// The flash no span of an RP2350 probe write on `board` may reach, in bytes from the start of the
/// flash: the two sectors its stored network is kept in, when its facts state them.
///
/// # Errors
/// A board this build does not know, and a stored-settings place its probe route cannot reach.
fn rp2350_kept(board: &str) -> Result<Vec<core::ops::Range<u32>>, String> {
    let table = catalog::load_board(board)
        .ok_or_else(|| format!("{board} is not a board this build knows. Nothing was written."))?;
    let Some(settings) = table.stored_settings else {
        return Ok(Vec::new());
    };
    let place = settings::place(board, &settings)?;
    let slots = u32::try_from(lamella_stored_settings::SLOTS).unwrap_or(u32::MAX);
    let stored_network = place.offset..place.offset.saturating_add(slots.saturating_mul(place.erase_unit));
    Ok(vec![stored_network])
}

/// Opens the probe `selector` chooses for an RP2350 route, wakes the part's debug port, and sets the
/// SWD clock to `clock_hz`: the first steps of each attempt of a write through
/// [`Programmer::Rp2350Probe`]. Answers with the part and the `DPIDR` it answered.
fn open_rp2350(
    selector: &lamella_probe::Selector,
    probe: Option<&str>,
    programmer: Programmer,
    clock_hz: u32,
) -> Result<(impl lamella_probe_core::TargetAccess, u32), crate::backends::Rp2350Failure> {
    use crate::backends::Rp2350Failure;

    let session = lamella_probe::open(selector)
        .map_err(|why| Rp2350Failure::Unopened(describe_probe_choice(&why, selector, probe, programmer)))?;
    let mut dap = lamella_probe_core::ArmDap::new(session.into_dap());
    let idcode = lamella_cmsis_dap_rp2350::connect(&mut dap).map_err(|why| {
        Rp2350Failure::Other(format!(
            "connecting to the RP2350: {}",
            lamella_flash_backend::FlashError::Probe(why)
        ))
    })?;
    if clock_hz != lamella_cmsis_dap_rp2350::FALLBACK_SWD_CLOCK_HZ {
        lamella_cmsis_dap_rp2350::set_swd_clock(&mut dap, clock_hz)
            .map_err(|why| Rp2350Failure::AtSpeed(format!("the probe did not take the clock: {why}")))?;
    }
    Ok((dap, idcode))
}

/// Writes `image` and `regions` through the RP2350 probe `route` names, on `board`: each its own
/// span, in [`rp2350_order`]'s order, in one session of the part routine, with the board's stored
/// network out of every span. Then each region's read-back is checked against its record's SHA-256.
/// A transfer fault at the faster SWD clock makes the whole write again at the fallback clock, as a
/// write of an image alone does.
fn write_rp2350_regions(
    route: Rp2350Route,
    board: &str,
    image: Option<&[u8]>,
    regions: &[region::RegionSpan],
    probe: Option<&str>,
    allow: &lamella_flash_backend::Allow,
    say: &mut dyn FnMut(&str),
) -> Result<region::RegionsReport, String> {
    use lamella_cmsis_dap_rp2350::Erase;

    let order = rp2350_order(image, regions);
    let spans = rp2350_spans(route.base, image, regions, &order)?;
    let keep = rp2350_kept(board)?;
    let erase = if route.block_erase { Erase::Blocks } else { Erase::Sectors };
    let selector = lamella_probe::Selector::named_or_environment(probe);
    let (identity, mechanism, written) = crate::backends::write_rp2350_for(
        |clock_hz, earlier, say| {
            let (dap, idcode) = open_rp2350(&selector, probe, route.programmer, clock_hz)?;
            let mut backend = crate::backends::Rp2350Probe::new(dap, idcode, RP2350_SETTLES)
                .erasing(erase)
                .remembering(earlier.clone())
                .saying(&mut *say);
            let written = backend.write_spans(&spans, &keep, allow);
            *earlier = backend.remembered();
            let mechanism = lamella_flash_backend::FlashBackend::mechanism(&backend);
            written
                .map(|(identity, written)| (identity, mechanism, written))
                .map_err(|why| crate::backends::rp2350_failure(why, clock_hz))
        },
        say,
    )?;
    rp2350_report(identity, mechanism, route.base, image, regions, &order, &written)
}

/// What an RP2350 probe write of `order`'s pieces did, piece by piece, once each region's read-back
/// is checked against its record's SHA-256.
///
/// # Errors
/// A region whose read-back's SHA-256 is not its record's, naming both.
fn rp2350_report(
    identity: lamella_flash_backend::PartIdentity,
    mechanism: &'static str,
    base: u32,
    image: Option<&[u8]>,
    regions: &[region::RegionSpan],
    order: &[Piece],
    written: &[lamella_cmsis_dap_rp2350::SpanWrite],
) -> Result<region::RegionsReport, String> {
    let mut report = region::RegionsReport { image: None, part: Some(identity.clone()), regions: Vec::new() };
    for (piece, write) in order.iter().zip(written) {
        match *piece {
            Piece::Image => {
                report.image = Some(lamella_flash_backend::Report {
                    mechanism,
                    identity: identity.clone(),
                    base,
                    bytes: image.map_or(0, <[u8]>::len),
                    held: write.held(),
                    verification: lamella_flash_backend::Verification::ReadBack,
                });
            }
            Piece::Region(index) => {
                let region = &regions[index];
                let read: Vec<u8> =
                    write.read.iter().flat_map(|word| word.to_le_bytes()).take(region.bytes.len()).collect();
                let found = lamella_pe::sha256::sha256(&read);
                if found != region.sha256 {
                    return Err(format!(
                        "{} read back from {:#010x} with the SHA-256 {}, and its record states {}: the \
                         region did not take.",
                        region.name,
                        region.base,
                        hex_of(&found),
                        hex_of(&region.sha256)
                    ));
                }
                let outcome = if write.held() {
                    region::RegionOutcome::Held
                } else {
                    region::RegionOutcome::Written { sectors: write.sectors_erased, bytes: write.bytes_programmed }
                };
                report.regions.push((region.name.clone(), outcome));
            }
        }
    }
    Ok(report)
}

/// `bytes` as lowercase hexadecimal, two digits a byte.
fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Writes `image` through the ST-LINK `open` opens, on `family`'s plan: the family's attach, memory access,
/// then the plan's erase, program and read-back, each said to `say` as it starts. `through` names
/// the probe in a refusal.
fn write_through_stlink(
    open: impl FnMut() -> Result<lamella_stlink::StLink, String>,
    family: StFamily,
    image: &lamella_flash_backend::Image<'_>,
    allow: &lamella_flash_backend::Allow,
    through: &str,
    say: &mut dyn FnMut(&str),
) -> Result<lamella_flash_backend::Report, String> {
    let stlink = attach_stlink(open, family, through)?;
    let mut backend = crate::backends::StProbe::new(stlink, family.plan()).saying(say);
    lamella_flash_backend::flash(
        &mut backend,
        image,
        lamella_flash_backend::VerifyPolicy::ReadBack,
        allow,
    )
    .map_err(|why| why.to_string())
}

/// Opens a probe with `open` and attaches with `attach`, and when the attach fails the way a probe
/// left mid-command fails, opens it once more and attaches again.
///
/// **A WRITE STOPPED PARTWAY LEAVES THE PROBE HOLDING A REPLY NOBODY READ**, so the next tool to
/// open it reads a timeout on its first command, while the one after that works -- what a person
/// meets after pressing Ctrl+C during a deploy and running it again. Re-opening reads past it. One
/// retry, never a loop: a probe that fails twice is not answering, and that is reported, with the
/// remedy.
///
/// # Errors
/// The open's own refusal; an attach that fails for any other reason; or one that fails twice.
fn attach_with_one_retry<P>(
    mut open: impl FnMut() -> Result<P, String>,
    mut attach: impl FnMut(&mut P) -> Result<(), lamella_probe_core::ProbeError>,
    through: &str,
) -> Result<P, String> {
    let mut probe = open()?;
    let first = match attach(&mut probe) {
        Ok(()) => return Ok(probe),
        Err(error) => error,
    };
    if !left_mid_command(&first) {
        return Err(format!("attaching to the board through {through}: {first}"));
    }
    drop(probe);
    let mut probe = open()?;
    match attach(&mut probe) {
        Ok(()) => Ok(probe),
        Err(second @ lamella_probe_core::ProbeError::Transport(_)) => {
            Err(format!("attaching to the board through {through}, on the second try: {second}"))
        }
        Err(second) => Err(format!(
            "attaching to the board through {through}: {second} (and {first} the time before). \
             Unplug the board's USB cable, plug it back in, and run the write again."
        )),
    }
}

/// Whether `error` is how a probe answers when an earlier session stopped partway through a
/// command: a reply that never came, or a transport that dropped one.
fn left_mid_command(error: &lamella_probe_core::ProbeError) -> bool {
    use lamella_probe_core::ProbeError;
    matches!(error, ProbeError::Timeout(_) | ProbeError::Transport(_))
}

/// Opens an ST-LINK with `open` and attaches it the way `family`'s plan says, retrying once on a
/// fresh open when the probe was left mid-command (see [`attach_with_one_retry`]). `through` names
/// the probe in a refusal.
fn attach_stlink(
    open: impl FnMut() -> Result<lamella_stlink::StLink, String>,
    family: StFamily,
    through: &str,
) -> Result<lamella_stlink::StLink, String> {
    attach_with_one_retry(open, |stlink| attach_plan(stlink, family), through)
}

/// Attaches an opened ST-LINK the way `family`'s plan says and opens memory access.
fn attach_plan(
    stlink: &mut lamella_stlink::StLink,
    family: StFamily,
) -> Result<(), lamella_probe_core::ProbeError> {
    use lamella_probe_core::TargetAccess as _;

    if family.plan().attach_under_reset {
        stlink.attach_under_reset(family.plan().low_power_debug)?;
    } else {
        stlink.connect()?;
    }
    stlink.init_mem()
}

/// A USB device as an external-probe route sees it when a serial names the probe: its identity, and
/// whether it presents a CMSIS-DAP interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDevice {
    /// USB vendor id.
    pub vendor_id: u16,
    /// USB product id.
    pub product_id: u16,
    /// Serial number, if the operating system reported one.
    pub serial: Option<String>,
    /// Product string, if the operating system reported one.
    pub product: Option<String>,
    /// Whether the device presents a CMSIS-DAP interface.
    pub speaks_cmsis_dap: bool,
}

/// The kind of probe that carries the serial an external-probe route was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalProbe {
    /// An ST-LINK, opened through its own protocol under this USB product id.
    StLink {
        /// The ST-LINK's USB product id.
        product_id: u16,
    },
    /// A CMSIS-DAP probe.
    CmsisDap,
    /// No attached device reports the serial.
    NotAttached,
}

/// Every attached USB device that could carry a probe serial: the CMSIS-DAP probes and the
/// vendor-class devices that are not, as `lamella devices --all-devices` lists them. Listing opens
/// nothing.
pub fn attached_usb_devices() -> Vec<UsbDevice> {
    let mut others = Vec::new();
    let probes = lamella_probe::list_reporting(&mut others);
    let listed = probes.iter().map(|probe| UsbDevice {
        vendor_id: probe.vendor_id,
        product_id: probe.product_id,
        serial: probe.serial.clone(),
        product: probe.product.clone(),
        speaks_cmsis_dap: true,
    });
    let passed_over = others.iter().map(|other| UsbDevice {
        vendor_id: other.vendor_id,
        product_id: other.product_id,
        serial: other.serial.clone(),
        product: other.product.clone(),
        speaks_cmsis_dap: false,
    });
    listed.chain(passed_over).collect()
}

/// Which kind of probe carries `serial`, decided by the USB identity of the device that reports it
/// and never by the serial's text.
///
/// An ST-LINK is recognized by ST's vendor id and an ST-LINK product id; any other device must
/// present a CMSIS-DAP interface. The serial matches whole and without regard to case, as the probe
/// ladder matches it, and a device listed through several interfaces counts once.
///
/// # Errors
/// When more than one device reports the serial, or the one that does is neither kind -- naming
/// every device it found.
pub fn external_probe_for(serial: &str, devices: &[UsbDevice]) -> Result<ExternalProbe, String> {
    let serial = serial.trim();
    let mut carrying: Vec<UsbDevice> = Vec::new();
    for device in devices {
        let reports_it = device
            .serial
            .as_deref()
            .is_some_and(|reported| reported.eq_ignore_ascii_case(serial));
        if !reports_it {
            continue;
        }
        match carrying
            .iter_mut()
            .find(|held| held.vendor_id == device.vendor_id && held.product_id == device.product_id)
        {
            Some(held) => held.speaks_cmsis_dap |= device.speaks_cmsis_dap,
            None => carrying.push(device.clone()),
        }
    }
    match carrying.as_slice() {
        [] => Ok(ExternalProbe::NotAttached),
        [device] if is_st_link(device.vendor_id, device.product_id) => {
            Ok(ExternalProbe::StLink { product_id: device.product_id })
        }
        [device] if device.speaks_cmsis_dap => Ok(ExternalProbe::CmsisDap),
        [device] => {
            let mut message = format!("the device reporting the serial number `{serial}` is ");
            message.push_str(&describe_usb_device(device));
            message.push_str(", which is neither an ST-LINK nor a CMSIS-DAP probe, so this route ");
            message.push_str("cannot drive it.");
            Err(message)
        }
        several => {
            let mut message = format!(
                "the serial number `{serial}` is reported by {} devices, so it names none of them:\n",
                several.len()
            );
            for device in several {
                message.push_str(&format!("  {}\n", describe_usb_device(device)));
            }
            message.push_str("Unplug the ones you do not mean, then name the probe again.");
            Err(message)
        }
    }
}

/// Whether a USB identity is an ST-LINK's: ST's vendor id and a product id of either ST-LINK
/// generation.
fn is_st_link(vendor_id: u16, product_id: u16) -> bool {
    use lamella_stlink::product_id::{V2, V2_1, V2EC, V3_FAMILY};
    vendor_id == lamella_stlink::ST_VENDOR_ID
        && ([V2, V2_1, V2EC].contains(&product_id) || V3_FAMILY.contains(&product_id))
}

/// A device in the words a refusal names it by: its vendor and product id, then its product string.
fn describe_usb_device(device: &UsbDevice) -> String {
    format!(
        "{:04x}:{:04x} {}",
        device.vendor_id,
        device.product_id,
        device.product.as_deref().unwrap_or("(no product string)")
    )
}
/// What an nRF51's debug-port id settles, and what it does not.
///
/// `0x0bb11477` is the GENERIC Cortex-M0 SW-DP id: an STM32F0 answers the same, so this separates a
/// micro:bit v1 from a v2 -- the confusion that erases a board -- and nothing finer.
pub const NRF51_SETTLES: &str = "a Cortex-M0 part, which separates a micro:bit v1 from a v2";
/// The same for the nRF52833's `0x2ba01477`, which it shares with STM32 M3/M4 parts.
pub const NRF52_SETTLES: &str = "a Cortex-M4 part, which separates a micro:bit v2 from a v1";
/// What the RP2350 backend's identify step settles.
///
/// **THE DEBUG-PORT ID WOULD NOT HAVE BEEN AN IDENTITY.** `0x4c013477` is family-wide -- a Pico 2,
/// a Pico 2 W and a Pimoroni Pico Plus 2 all answer it -- so the backend reads the 64-bit OTP chip
/// id instead, which is unique to the board and is the same value its bootloader publishes as a
/// USB serial.
pub const RP2350_SETTLES: &str = "this board's own OTP chip id, which no other board shares";
/// What the RP2040 backend's identify step settles, and what it cannot.
///
/// **THIS PART HAS NO OTP CHIP ID, so the RP2350's answer is not available here and saying
/// otherwise would be the more dangerous kind of wrong.** `0x0bc12477` is answered by every RP2040:
/// it separates a Pico from a Pico 2 -- the confusion that erases a board, because the two take the
/// same probe and the same connector -- and it does not separate a Pico from a Pico W, nor one Pico
/// from another. The RP2040's unique id lives in the QSPI flash device rather than the die, so
/// reading it means going through the flash chip; naming a board on a bench holding several is
/// still `--probe` and the wiring, not anything the part will tell you.
pub const RP2040_SETTLES: &str =
    "an RP2040 part, which separates a Pico from a Pico 2 and not one Pico from another";
/// A probe-selection failure in terms that name the next move.
///
/// **THE AMBIGUOUS CASE IS THE ONE THAT MATTERS.** A route with no vendor/product filter sees every
/// attached probe, so a bench with two of them has to be told which -- and the cost of guessing is
/// that the write succeeds against the wrong board and says nothing.
/// The same guidance for the ST-LINK opener, whose error type is the core one.
///
/// **A SEPARATE FUNCTION AND NOT A CONVERSION**, because the ADVICE differs where it matters. On an
/// ambiguous bench the CMSIS-DAP message can offer the bootloader volume as a way round; a NUCLEO
/// has no volume this verb writes, so offering one would send a reader after something that is not
/// there. What is shared is the refusal itself: this will not guess, because writing the wrong
/// board succeeds and reports success.
fn describe_stlink_choice(error: lamella_probe_core::ProbeError) -> String {
    match error {
        lamella_probe_core::ProbeError::Ambiguous(names) => {
            let mut message = String::from(
                "more than one ST-LINK of this generation is attached, and they are
",
            );
            message.push_str(
                "indistinguishable until one is named:
",
            );
            for name in &names {
                message.push_str(&format!(
                    "  {name}
"
                ));
            }
            message.push_str(
                "
Name one with --probe <serial-number>, or set LAMELLA_PROBE_SERIAL.
",
            );
            message.push_str(
                "`lamella devices` lists what is attached.

",
            );
            message.push_str("This will not guess -- writing the wrong board succeeds and ");
            message.push_str("reports success.");
            message
        }
        other => format!("opening the board's ST-LINK: {other}"),
    }
}

/// `refusal`, a route's refusal before anything was written, saying so, as every hardware refusal
/// does: a probe that could not be chosen or opened.
pub(crate) fn nothing_written(refusal: String) -> String {
    format!("{refusal}\n\nNothing was written.")
}

/// A probe-selection failure, worded for the person holding the board.
///
/// The interesting case is the refusal: several probes are attached, the route has no way to tell
/// which is wired to the board that was named, and it stops. So the message lists every candidate
/// and says how to name one, because the remedy is to pick and the reader should not have to go
/// and look them up.
///
/// `selector` is what the route asked for and `named` is the `--probe` value, if one was given, so a
/// serial that matched nothing is refused by that serial and by where it came from. `programmer`
/// decides whether a bootloader volume is offered as the way round: only a board that has one is
/// sent to look for it.
#[must_use]
pub fn describe_probe_choice(
    error: &lamella_probe::ProbeError,
    selector: &lamella_probe::Selector,
    named: Option<&str>,
    programmer: Programmer,
) -> String {
    match error {
        lamella_probe::ProbeError::Ambiguous(names) => {
            let mut message = String::from(
                "more than one probe is attached and this route has no way to tell which is on 
",
            );
            message.push_str(
                "your board:
",
            );
            for name in names {
                message.push_str(&format!(
                    "  {name}
"
                ));
            }
            message.push_str(
                "
Name one with --probe <serial-number>, or set LAMELLA_PROBE_SERIAL.
",
            );
            message.push_str(
                "`lamella devices` lists what is attached.

",
            );
            message.push_str("This will not guess -- writing the wrong board succeeds and ");
            message.push_str("reports success.");
            message
        }
        lamella_probe::ProbeError::NotFound => {
            let given_serial = named.map(|given| lamella_probe_core::selection::serial_named(given.trim()));
            let mut message = match selector.serial.as_deref() {
                Some(serial) if given_serial.is_some_and(|given| given.eq_ignore_ascii_case(serial)) => {
                    format!("no attached probe has the serial number `{serial}`, which --probe named.
")
                }
                Some(serial) => {
                    let mut message = format!("no attached probe has the serial number `{serial}`, which ");
                    message.push_str(lamella_probe::PROBE_SERIAL_ENV);
                    message.push_str(" names.
Correct or unset it, or name the probe with --probe.
");
                    message
                }
                None => {
                    let mut message = String::from("no probe is attached, or the one that is reports ");
                    message.push_str("no serial number and so cannot be named.
");
                    message
                }
            };
            message.push_str("`lamella devices` lists every attached probe with its serial number.");
            let st_route = matches!(programmer, Programmer::StExternalProbe { .. });
            if st_route && selector.serial.is_none() {
                message.push_str("\nAn ST-LINK is used only when its serial number is named.");
            }
            if programmer.has_bootloader_volume_route() {
                message.push_str("

To flash this board without a probe, drop the image on its ");
                message.push_str("bootloader volume instead --
that is what this verb does by default.");
            }
            message
        }
        other => other.to_string(),
    }
}
/// Whether `image` is already a UF2, by the magic every block starts with.
///
/// **A UF2 WRAPPED TWICE IS A FILE THE BOOTLOADER IGNORES**, and it fails the way this whole route
/// fails: silently, with the drive still mounted and nothing said.
pub fn is_uf2(image: &[u8]) -> bool {
    image.len() >= 4
        && u32::from_le_bytes([image[0], image[1], image[2], image[3]])
            == lamella_flash_format::uf2::MAGIC_START0
}
/// A UF2 block, for reporting how many crossed.
pub const UF2_BLOCK: usize = 512;
/// What to print for a board this build cannot write.
///
/// **IT NAMES WHAT IS MISSING RATHER THAN REPORTING A CAPABILITY GAP.** The reader's question is
/// "can I use my board", and the honest answer distinguishes a board nobody has taught this tool
/// about from one that cannot work -- they are completely different waits.
///
/// **NO BUILD OF THIS TOOL WRITES A BOARD THAT ANOTHER BUILD REFUSES**, so the wording never
/// implies one does. A route is a row in [`PROGRAMMING`], not a cargo feature.
/// Why this tree names no ahead-of-time target for a board.
///
/// **THE BUILD QUESTION AND THE WRITE QUESTION HAVE DIFFERENT ANSWERS, AND A CALLER THAT ASKS ONE
/// MUST NOT BE TOLD THE OTHER.** "What do I compile for this board" and "how do I write this board"
/// are separate questions, and a caller asking one is never refused for want of the other's answer.
///
/// Returned rather than rendered, because the sentence depends on the verb the reader typed and
/// this crate does not know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoAotTarget {
    /// The catalog does not carry this board; the string is the catalog's own wording.
    UnknownBoard(String),
    /// This tree can WRITE the board and nothing names a target to compile for it.
    ///
    /// Suggesting `lamella flash` is honest here and nowhere else.
    WritableButNotBuildable,
    /// This tree can neither compile for the board nor write it.
    ///
    /// **A SUGGESTION TO FLASH IT IS FALSE IN THIS STATE**, which is the trap this variant exists
    /// to keep a caller out of: the board is real, the catalog carries it, and neither verb works.
    NeitherBuildableNorWritable,
}

/// The ahead-of-time target this tree compiles for `board_id`, WITHOUT asking how it is written.
///
/// **ONE PLACE ANSWERS THIS.** The target lives on the programming row, beside the flash base,
/// which is an accident of where it was first written down rather than a claim that compiling and
/// writing are one question -- and reading it through [`programmer_for`] makes a caller inherit the
/// write question's refusal. A `--format bin` writes a file to disk and needs only this.
///
/// # Errors
/// [`NoAotTarget`], which distinguishes an unknown board from a board this tree can write but not
/// compile for, and from one it can do neither with. The caller words it, because the wording
/// depends on the verb that was run.
#[must_use = "a refused target is the answer, not an error to discard"]
pub fn aot_target_for(board_id: &str) -> Result<&'static str, NoAotTarget> {
    if let Err(error) = catalog::resolve(board_id) {
        return Err(NoAotTarget::UnknownBoard(error));
    }
    match PROGRAMMING.iter().find(|row| row.board == board_id) {
        Some(row) => row.aot_target.ok_or(NoAotTarget::WritableButNotBuildable),
        None => Err(NoAotTarget::NeitherBuildableNorWritable),
    }
}

/// The text `lamella flash` refuses `board` with when no programming row says how to write it: the
/// boards it can write and how, why that list is short, and what `lamella build --board` does for
/// the board instead.
pub fn cannot_write(board: &str) -> String {
    let mut text = format!("lamella flash: nothing states how to write {board}.\n\n");
    text.push_str("it can write:\n");
    for row in PROGRAMMING {
        text.push_str(&format!(
            "  {:<16} {}\n",
            row.board,
            row.programmer.description()
        ));
    }
    text.push_str(
        "\nthat list is short because no board file states how a board is PROGRAMMED --\nthe \
         board files declare how a running board is TALKED TO, which is a different fact, so \
         every\nmechanism here is added by hand.\n\n\
         `lamella build <file> --board ",
    );
    text.push_str(board);
    text.push_str("`\ncompiles it and measures the result against this board's budget. That\n");
    text.push_str("measurement is of the ASSEMBLY, not of a flash image -- the image is what\n");
    text.push_str("`--format` produces, and producing one needs the missing fact above.\n");
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_esp_image::{FlashSettings, FlashSize, SpiMode};

    /// The ESP32-C6-DevKitC-1's flash, as its row gives it: 8 MB, in DIO at 40 MHz.
    const C6_DEVKITC_1_FLASH: FlashSettings = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb8, frequency_mhz: 40 };

    /// The ESP32-S31-Function-CoreBoard-1's flash, as its row gives it: 16 MB, in DIO at 80 MHz.
    const S31_COREBOARD_1_FLASH: FlashSettings = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb16, frequency_mhz: 80 };

    /// **THE ROOM A BUILD IS TOLD OF IS THE LARGEST IMAGE A WRITE TAKES**, on every board that states a
    /// flash size: an image of exactly that many bytes fits, and one byte more does not. A bootloader
    /// that the write keeps counts on both sides.
    #[test]
    fn the_room_for_an_image_is_the_largest_that_is_written() {
        use placement::{BootloaderChoice, placement_for};
        let mut compared = 0;
        for row in PROGRAMMING {
            let Ok(placement) = placement_for(row, row.programmer, BootloaderChoice::Keep) else {
                continue;
            };
            let board = row.board;
            let room = image_room(board, &placement).unwrap_or_else(|e| panic!("{board}: {e}"));
            let fits = |length: usize| refuse_unless_length_fits(board, length, &placement).is_ok();
            let Some(room) = room else {
                assert!(fits(1 << 30), "{board}: no flash size is stated, so nothing is compared");
                continue;
            };
            compared += 1;
            assert!(fits(room as usize), "{board}: {room} bytes");
            assert!(!fits(room as usize + 1), "{board}: one byte more than {room}");
        }
        assert!(compared > 0, "some board states its flash");

        let zero = programmer_for("arduino-zero").expect("the Arduino Zero is written");
        let kept = placement_for(zero, zero.programmer, BootloaderChoice::Keep).expect("its bootloader stays");
        assert_eq!(image_room("arduino-zero", &kept), Ok(Some((256 - 8) * 1024)), "256 KB, less 8 for the bootloader");
    }

    /// **THE FLASH THAT HOLDS A BOARD'S STORED SETTINGS IS NOT THE IMAGE'S.** The Pico 2 W keeps the network it joins in the
    /// last 8 KiB of its flash, and an image that reached there would erase it.
    #[test]
    fn the_flash_that_holds_a_boards_stored_settings_is_not_the_images() {
        use placement::{BootloaderChoice, placement_for};
        for (board, settings) in [
            ("raspberrypi-pico-2-w", 0x3F_E000),
            ("pimoroni-pico-plus-2-w", 0xFF_E000),
            ("pimoroni-pico-lipo-2-xl-w", 0xFF_E000),
        ] {
            let row = programmer_for(board).expect("the board is written");
            let placement = placement_for(row, row.programmer, BootloaderChoice::Keep).expect("an image has a place");
            assert_eq!(image_room(board, &placement), Ok(Some(settings)), "{board}");
            assert!(refuse_unless_length_fits(board, settings as usize, &placement).is_ok(), "{board}");
            let refusal = refuse_unless_length_fits(board, settings as usize + 1, &placement).expect_err("one byte more");
            assert!(refusal.contains("8192 B of it kept at the end for the board's stored settings"), "{board}: {refusal}");
        }
    }

    /// **AN ESPRESSIF IMAGE STARTS WHERE THE CHIP'S ROM BOOTS IT FROM,** and what lies in front of that is not the image's
    /// either: 8 KiB of the ESP32-S31's 16 MiB.
    #[test]
    fn the_flash_in_front_of_an_espressif_image_is_not_the_images() {
        use placement::{BootloaderChoice, placement_for};
        let board = "espressif-esp32-s31-function-coreboard-1";
        let row = programmer_for(board).expect("the board is written");
        let placement = placement_for(row, row.programmer, BootloaderChoice::Keep).expect("an image has a place");
        assert_eq!(placement.base(), 0x2000, "the premise");
        let room = 16 * 1024 * 1024 - 0x2000;
        assert_eq!(image_room(board, &placement), Ok(Some(room)));
        assert!(refuse_unless_length_fits(board, room as usize, &placement).is_ok());
        refuse_unless_length_fits(board, room as usize + 1, &placement).expect_err("one byte past the end of the flash");
    }

    /// **A `.uf2` IS MEASURED BEFORE IT IS COPIED TO A BOOTLOADER'S DRIVE.** Its last block lies 5 MiB into the flash of a
    /// board that has 4, and the drive takes the copy and writes what it can.
    #[test]
    fn a_uf2_past_the_boards_flash_is_refused_before_it_is_copied() {
        let row = pico2();
        let volume = route_for(row, None).expect("the bootloader's drive is the board's route");
        let uf2 = |image: &[u8], base: u32| crate::artifact::Format::Uf2 { family: RP2350_UF2_FAMILY }.render(image, base);
        let mut apart = numbered(uf2(&stamped(256), RP2_XIP_BASE), 0, 2);
        apart.extend(numbered(uf2(&[0xAA; 256], RP2_XIP_BASE + 0x50_0000), 1, 2));
        let path = image_file("uf2-volume-fit", "oversized.uf2", &apart);
        let refusal = prepare_image(&path, row, volume, &placed(row, volume)).expect_err("it does not fit");
        assert!(refusal.contains("too many"), "{refusal}");

        let fits = uf2(&stamped(256), RP2_XIP_BASE);
        let path = image_file("uf2-volume-fit", "fits.uf2", &fits);
        assert_eq!(prepare_image(&path, row, volume, &placed(row, volume)).expect("it fits").bytes, fits);
    }

    /// **A `.uf2` FOR RAM TAKES NONE OF THE FLASH,** so it is copied as it stands. The boot ROM loads such a file and starts it (RP2040
    /// datasheet 2.8.4.2, RP2350 datasheet 5.5.2). A program that erases the flash is one, because it cannot stand in what it erases.
    #[test]
    fn a_uf2_for_ram_is_copied_to_a_volume_whatever_the_flash_holds() {
        for (board, family, elsewhere) in [
            ("raspberrypi-pico-2", RP2350_UF2_FAMILY, 0x13FF_C000),
            ("raspberrypi-pico-2-w", RP2350_UF2_FAMILY, 0x13FF_C000),
            ("raspberrypi-pico", RP2040_UF2_FAMILY, 0x1500_0000),
        ] {
            let row = programmer_for(board).expect("the board has a route");
            let volume = route_for(row, None).expect("the bootloader's drive is the board's route");
            for base in [0x2000_0000, elsewhere] {
                let file = crate::artifact::Format::Uf2 { family }.render(&[0xAA; 512], base);
                let path = image_file("uf2-volume-ram", &format!("{board}-{base:08x}.uf2"), &file);
                let taken = prepare_image(&path, row, volume, &placed(row, volume));
                assert_eq!(taken.expect("it is written to no flash").bytes, file, "{board}, {base:#010x}");
            }
        }
    }

    /// A write stopped partway leaves the probe holding a reply nobody read, and the next open's
    /// first command times out while the one after that works -- measured on a 32F746GDISCOVERY's
    /// ST-LINK after a killed external-flash write. The attach opens once more and goes on.
    #[test]
    fn an_attach_after_a_stopped_write_retries_once_on_a_fresh_open() {
        let mut opens = 0;
        let mut attaches = 0;
        let attached = attach_with_one_retry(
            || {
                opens += 1;
                Ok(opens)
            },
            |probe: &mut i32| {
                attaches += 1;
                if *probe == 1 {
                    Err(lamella_probe_core::ProbeError::Transport("the ST-LINK's reply read failed".to_owned()))
                } else {
                    Ok(())
                }
            },
            "the board's ST-LINK",
        );
        assert_eq!(attached, Ok(2), "the second open is the one handed back");
        assert_eq!((opens, attaches), (2, 2));
    }

    /// A probe gone silent twice is told to be replugged once.
    #[test]
    fn an_attach_whose_probe_goes_silent_twice_says_it_once() {
        let refusal = attach_with_one_retry(
            || Ok(()),
            |_: &mut ()| Err(lamella_probe_core::ProbeError::Transport("the ST-LINK's reply read failed".to_owned())),
            "the board's ST-LINK",
        )
        .expect_err("silent twice");
        assert_eq!(refusal.matches("Unplug").count(), 1, "{refusal}");
        assert!(refusal.contains("the probe stopped answering"), "{refusal}");
    }

    /// Once, never a loop: a probe that times out twice is reported, with what to do about it.
    #[test]
    fn an_attach_that_times_out_twice_says_what_to_do() {
        let mut opens = 0;
        let refusal = attach_with_one_retry(
            || {
                opens += 1;
                Ok(())
            },
            |_: &mut ()| Err(lamella_probe_core::ProbeError::Timeout("the probe's reply")),
            "the board's ST-LINK",
        )
        .expect_err("two timeouts");
        assert_eq!(opens, 2);
        assert!(refusal.contains("Unplug the board's USB cable"), "{refusal}");
    }

    /// An attach that fails for any other reason is not a probe left mid-command, and is not
    /// retried: the second try would fail the same way and hide the first reading.
    #[test]
    fn an_attach_refused_for_another_reason_is_not_retried() {
        let mut opens = 0;
        let refusal = attach_with_one_retry(
            || {
                opens += 1;
                Ok(())
            },
            |_: &mut ()| Err(lamella_probe_core::ProbeError::Device("the target refused the debug port")),
            "the board's ST-LINK",
        )
        .expect_err("refused");
        assert_eq!(opens, 1);
        assert!(refusal.contains("the target refused the debug port"), "{refusal}");
    }

    /// **NO ROUTE WRITES TO A STANDARD STREAM.** What a route says goes to the `say` its caller
    /// passes, because both streams are the caller's: standard output carries a program's own
    /// output under `lamella run` and a protocol's frames under a stdio server, where one stray
    /// line is a frame no client can parse.
    ///
    /// Read from the sources, so the paths no test can drive without a board are covered too.
    #[test]
    fn no_route_writes_to_a_standard_stream() {
        fn sources(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("the crate's sources can be listed") {
                let path = entry.expect("a directory entry").path();
                if path.is_dir() {
                    sources(&path, found);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    found.push(path);
                }
            }
        }
        let writes = [
            concat!("print", "!("),
            concat!("println", "!("),
            concat!("dbg", "!("),
            concat!("stdout", "("),
            concat!("stderr", "("),
        ];
        let mut files = Vec::new();
        sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        assert!(files.len() > 5, "the crate's sources were found: {files:?}");
        let mut found = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file).expect("a source file reads as text");
            for (index, line) in text.lines().enumerate() {
                let code = line.split("//").next().unwrap_or_default();
                if writes.iter().any(|write| code.contains(write)) {
                    found.push(format!("{}:{}: {}", file.display(), index + 1, line.trim()));
                }
            }
        }
        assert!(found.is_empty(), "a route wrote to a standard stream:\n{}", found.join("\n"));
    }

    /// The build question is answered for every board, in the three states a board can be in.
    ///
    /// **THE STATES ARE DERIVED FROM THE TABLE, NOT LISTED HERE.** A test naming three board ids
    /// would pass while the table beneath it changed shape, which is how a fixture outlives the
    /// thing it fixes. Each state is found in the table at run time, and the test says so when a
    /// state has no example left rather than quietly checking two of three.
    #[test]
    fn the_build_question_is_answered_without_asking_the_write_question() {
        let buildable = PROGRAMMING.iter().find(|row| row.aot_target.is_some());
        let writable_only = PROGRAMMING.iter().find(|row| row.aot_target.is_none());
        let buildable = buildable.expect("some board names an ahead-of-time target");
        let writable_only = writable_only.expect("some board is writable and names no target");

        assert_eq!(
            aot_target_for(buildable.board),
            Ok(buildable.aot_target.expect("selected for having one")),
            "a buildable board answers its target"
        );
        assert_eq!(
            aot_target_for(writable_only.board),
            Err(NoAotTarget::WritableButNotBuildable),
            "a writable board with no target says which of the two it is"
        );
    }

    /// A board the catalog carries and this table does not is NOT told how to write it.
    ///
    /// It is the majority case, and it must not be answered with the WRITE question's refusal.
    ///
    /// The board is found rather than named, for the reason above.
    #[test]
    fn a_board_this_table_does_not_carry_is_distinguished_from_one_it_does() {
        let in_table: Vec<&str> = PROGRAMMING.iter().map(|row| row.board).collect();
        let absent = catalog::BOARDS
            .iter()
            .map(|(id, _)| *id)
            .find(|id| !in_table.contains(id))
            .expect("some catalogued board has no programming row");

        assert_eq!(
            aot_target_for(absent),
            Err(NoAotTarget::NeitherBuildableNorWritable),
            "{absent}: the catalog carries it and this table does not, and that is its own state"
        );
    }

    /// A board nothing carries is an unknown board, not a board with no target.
    #[test]
    fn an_unknown_board_is_refused_as_unknown_rather_than_as_untargeted() {
        match aot_target_for("no-such-board-exists-here") {
            Err(NoAotTarget::UnknownBoard(reason)) => assert!(
                reason.contains("no-such-board-exists-here"),
                "it names what was asked for: {reason}"
            ),
            other => panic!("an unknown board is its own answer, got {other:?}"),
        }
    }

    /// A linked ELF32 executable with one loadable segment per `(physical address, bytes)`.
    fn linked_elf(segments: &[(u32, &[u8])]) -> Vec<u8> {
        const HEADER: usize = 52;
        const PROGRAM_HEADER: usize = 32;
        let word = |value: usize| u32::try_from(value).expect("a 32-bit field");
        let half = |value: usize| u16::try_from(value).expect("a 16-bit field");
        let mut elf = vec![0u8; HEADER + PROGRAM_HEADER * segments.len()];
        // ELFCLASS32, ELFDATA2LSB, EV_CURRENT; then ET_EXEC for EM_ARM.
        elf[..7].copy_from_slice(&[0x7F, b'E', b'L', b'F', 1, 1, 1]);
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&40u16.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[28..32].copy_from_slice(&word(HEADER).to_le_bytes());
        elf[40..42].copy_from_slice(&half(HEADER).to_le_bytes());
        elf[42..44].copy_from_slice(&half(PROGRAM_HEADER).to_le_bytes());
        elf[44..46].copy_from_slice(&half(segments.len()).to_le_bytes());
        for (index, (address, bytes)) in segments.iter().enumerate() {
            let at = HEADER + PROGRAM_HEADER * index;
            let (offset, length) = (word(elf.len()), word(bytes.len()));
            // PT_LOAD, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz.
            for (field, value) in
                [(0, 1), (4, offset), (8, *address), (12, *address), (16, length), (20, length)]
            {
                elf[at + field..at + field + 4].copy_from_slice(&value.to_le_bytes());
            }
            elf.extend_from_slice(bytes);
        }
        elf
    }

    /// `bytes` in a file named `name`, in a scratch directory of the calling test's own.
    fn image_file(test: &str, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let directory = std::env::temp_dir()
            .join(format!("lamella-flash-routes-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        let path = directory.join(name);
        std::fs::write(&path, bytes).expect("the image file");
        path
    }

    /// A body that carries the RP2350 boot block, so an image made of it is not refused as
    /// unstamped.
    fn stamped(length: usize) -> Vec<u8> {
        let mut body = vec![0u8; length];
        body[0x40..0x44].copy_from_slice(&PICOBIN_BLOCK_START.to_le_bytes());
        body
    }

    fn pico2() -> &'static Programming {
        programmer_for("raspberrypi-pico-2").expect("raspberrypi-pico-2 is routed")
    }

    /// Where the default write through `route` puts an image on `row`'s board.
    fn placed(row: &Programming, route: Programmer) -> placement::Placement {
        placement::placement_for(row, route, placement::BootloaderChoice::Keep)
            .expect("every routed board has a default placement")
    }

    /// A serial named with `--probe` that no attached probe carries is refused by that serial, and a
    /// board with no bootloader volume is not sent looking for one.
    #[test]
    fn a_named_probe_nothing_carries_is_refused_by_its_serial_and_offers_no_volume_it_lacks() {
        let serial = "NOSUCHPROBE0000";
        let selector = lamella_probe::Selector::by_serial(serial);
        for programmer in [
            Programmer::StExternalProbe { family: StFamily::H7 },
            Programmer::SamExternalProbe { family: SamFamily::Samd21 },
        ] {
            let text = describe_probe_choice(
                &lamella_probe::ProbeError::NotFound,
                &selector,
                Some(serial),
                programmer,
            );
            let route = programmer.description();
            assert!(text.contains(serial), "{route}: names the serial nothing carries: {text}");
            assert!(text.contains("--probe"), "{route}: says where that serial came from: {text}");
            assert!(!text.contains("no probe is attached"), "{route}: probes may be attached: {text}");
            assert!(!text.contains("volume"), "{route}: has no bootloader volume: {text}");
        }
    }

    /// A serial that came from the environment is reported as the environment's, so a stale export is
    /// what the reader goes to correct.
    #[test]
    fn a_serial_from_the_environment_is_refused_as_the_environments() {
        let selector = lamella_probe::Selector::by_serial("STALEEXPORT0000");
        let text = describe_probe_choice(
            &lamella_probe::ProbeError::NotFound,
            &selector,
            None,
            Programmer::StExternalProbe { family: StFamily::H7 },
        );
        assert!(text.contains("STALEEXPORT0000"), "names the serial: {text}");
        assert!(text.contains("LAMELLA_PROBE_SERIAL"), "names where it came from: {text}");
    }

    /// **THE REPLUG SENTENCE IS FOR A PROBE THAT HAD ANSWERED.** A device that never did, or that could not
    /// be opened, is named, with what it may be: a replug cures neither one that is no probe nor one another
    /// program holds.
    #[test]
    fn only_a_probe_that_had_answered_is_told_to_be_replugged() {
        let describe = |error: &lamella_probe::ProbeError| {
            describe_probe_choice(
                error,
                &lamella_probe::Selector::by_serial("E6610000000000B2"),
                None,
                Programmer::SamExternalProbe { family: SamFamily::Samd21 },
            )
        };
        let stopped = lamella_probe::ProbeError::Dap(lamella_probe::DapError::Transport(lamella_probe::TransportError(
            "USB transfer timed out".to_owned(),
        )));
        assert_eq!(
            describe(&stopped),
            "the probe stopped answering (USB transfer timed out). Unplug its USB cable, plug it back in, and \
             run this again."
        );
        let never = lamella_probe::ProbeError::NoAnswer {
            device: "1234:5678 serial E6610000000000B2".to_owned(),
            why: "USB transfer timed out".to_owned(),
        };
        let said = describe(&never);
        assert!(said.contains("1234:5678 serial E6610000000000B2") && said.contains("CMSIS-DAP"), "{said}");
        assert!(!said.contains("Unplug"), "{said}");
        let unopened = lamella_probe::ProbeError::Unopened {
            device: "1234:5678 serial E6610000000000B2".to_owned(),
            why: "access denied".to_owned(),
        };
        let said = describe(&unopened);
        assert!(said.contains("1234:5678 serial E6610000000000B2") && said.contains("access denied"), "{said}");
        assert!(!said.contains("Unplug"), "{said}");
    }

    /// **EVERY ROUTE SAYS A SILENT PROBE THE SAME WAY,** whichever error type carried it and whatever came
    /// before it in the sentence.
    #[test]
    fn a_silent_probe_reads_the_same_through_both_error_types() {
        let through_the_seam = lamella_probe_core::ProbeError::Transport("probe transport error: USB transfer timed out".to_owned());
        let at_the_open = lamella_probe::ProbeError::Dap(lamella_probe::DapError::Transport(lamella_probe::TransportError(
            "USB transfer timed out".to_owned(),
        )));
        assert_eq!(through_the_seam.to_string(), at_the_open.to_string());
        assert_eq!(
            lamella_flash_backend::FlashError::Probe(through_the_seam.clone()).to_string(),
            through_the_seam.to_string()
        );
    }

    /// **A PROBE NAMED BY ITS ID, `probe:<serial-number>`, IS REFUSED AS THE `--probe` THAT NAMED IT**, in
    /// either case: the id is what a device list prints, and a refusal that blamed
    /// `LAMELLA_PROBE_SERIAL` sent the reader to correct a variable nobody set.
    #[test]
    fn a_probe_named_by_its_id_that_nothing_carries_is_refused_as_the_options() {
        for named in ["probe:NOSUCHPROBE0000", "PROBE:nosuchprobe0000"] {
            let text = describe_probe_choice(
                &lamella_probe::ProbeError::NotFound,
                &lamella_probe::Selector::named_or_environment(Some(named)),
                Some(named),
                Programmer::StExternalProbe { family: StFamily::H7 },
            );
            assert!(text.to_ascii_lowercase().contains("nosuchprobe0000"), "names the serial: {text}");
            assert!(text.contains("which --probe named"), "{named}: names where it came from: {text}");
            assert!(!text.contains("LAMELLA_PROBE_SERIAL"), "{named}: the environment named nothing: {text}");
        }
    }

    /// A Pico's probe route that found nothing still points at the bootloader volume, which a Pico
    /// has and which this verb writes by default.
    #[test]
    fn a_pico_probe_route_that_found_nothing_still_offers_its_volume() {
        let text = describe_probe_choice(
            &lamella_probe::ProbeError::NotFound,
            &lamella_probe::Selector::any(),
            None,
            Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true },
        );
        assert!(text.contains("bootloader volume"), "a Pico has one: {text}");
    }

    /// A device as the probe listing reports it.
    fn usb(vendor_id: u16, product_id: u16, serial: &str, speaks_cmsis_dap: bool) -> UsbDevice {
        UsbDevice {
            vendor_id,
            product_id,
            serial: Some(serial.to_owned()),
            product: Some(format!("device {vendor_id:04x}:{product_id:04x}")),
            speaks_cmsis_dap,
        }
    }

    /// The probe kind comes from the USB identity of the device carrying the serial, never from the
    /// serial's text: an ST-LINK whose serial is short is an ST-LINK, a CMSIS-DAP probe whose serial
    /// has an ST-LINK's length is a CMSIS-DAP probe, and the serial matches whole, without regard
    /// to case.
    #[test]
    fn a_named_serial_chooses_the_probe_kind_by_the_identity_of_the_device_carrying_it() {
        let v3s = lamella_stlink::product_id::V3S;
        let devices = [
            usb(lamella_stlink::ST_VENDOR_ID, v3s, "PROBE00000001", false),
            usb(0x1fc9, 0x0143, "0123456789ABCDEF01234567", true),
        ];
        let st_link = Ok(ExternalProbe::StLink { product_id: v3s });
        assert_eq!(external_probe_for("PROBE00000001", &devices), st_link);
        assert_eq!(external_probe_for("probe00000001", &devices), st_link);
        assert_eq!(
            external_probe_for("0123456789ABCDEF01234567", &devices),
            Ok(ExternalProbe::CmsisDap)
        );
        assert_eq!(external_probe_for("PROBE0000000", &devices), Ok(ExternalProbe::NotAttached));
    }

    /// Every ST-LINK generation's product id is an ST-LINK, and a device under ST's vendor id that is
    /// not one -- its USB DFU bootloader, `0xdf11` -- is refused by name rather than driven.
    #[test]
    fn every_st_link_product_id_is_an_st_link_and_no_other_st_device_is() {
        use lamella_stlink::product_id::{V2, V2_1, V2EC, V3_FAMILY};
        for product_id in [V2, V2_1, V2EC].into_iter().chain(V3_FAMILY) {
            let devices = [usb(lamella_stlink::ST_VENDOR_ID, product_id, "SERIAL1", false)];
            assert_eq!(
                external_probe_for("SERIAL1", &devices),
                Ok(ExternalProbe::StLink { product_id })
            );
        }
        let dfu = [usb(lamella_stlink::ST_VENDOR_ID, 0xdf11, "SERIAL1", false)];
        let refusal = external_probe_for("SERIAL1", &dfu).expect_err("a DFU bootloader is no probe");
        assert!(refusal.contains("0483:df11"), "names what it found: {refusal}");
    }

    /// A probe listed through its CMSIS-DAP interface and a sibling vendor interface is one device,
    /// so its serial is not refused as ambiguous.
    #[test]
    fn one_probe_listed_through_two_interfaces_is_one_device() {
        let devices = [usb(0x1fc9, 0x0143, "SERIAL2", true), usb(0x1fc9, 0x0143, "SERIAL2", false)];
        assert_eq!(external_probe_for("SERIAL2", &devices), Ok(ExternalProbe::CmsisDap));
    }

    /// A serial that two different devices report names neither, and the refusal names both.
    #[test]
    fn a_serial_two_devices_report_is_refused_naming_both() {
        let devices = [
            usb(lamella_stlink::ST_VENDOR_ID, lamella_stlink::product_id::V2, "000000000001", false),
            usb(0x2e8a, 0x000c, "000000000001", true),
        ];
        let refusal =
            external_probe_for("000000000001", &devices).expect_err("two devices, one serial");
        assert!(refusal.contains("0483:3748"), "names the first: {refusal}");
        assert!(refusal.contains("2e8a:000c"), "names the second: {refusal}");
    }

    /// A device carrying the serial that is neither an ST-LINK nor a CMSIS-DAP probe is refused by
    /// name rather than driven.
    #[test]
    fn a_serial_on_a_device_that_is_no_probe_is_refused_naming_it() {
        let devices = [usb(0x0403, 0x6001, "SERIAL3", false)];
        let refusal =
            external_probe_for("SERIAL3", &devices).expect_err("a serial bridge is no probe");
        assert!(refusal.contains("0403:6001"), "names what it found: {refusal}");
    }

    /// An STM32 external-probe route with nothing named says that an ST-LINK is taken only by its
    /// serial, since the candidates it counted were CMSIS-DAP probes.
    #[test]
    fn an_st_external_route_with_nothing_named_says_an_st_link_needs_its_serial() {
        let text = describe_probe_choice(
            &lamella_probe::ProbeError::NotFound,
            &lamella_probe::Selector::any(),
            None,
            Programmer::StExternalProbe { family: StFamily::H7 },
        );
        assert!(text.contains("ST-LINK"), "says how an ST-LINK is chosen: {text}");
    }

    /// An external-probe STM32 route is a probe route that takes the family plan's facts and filters
    /// no USB identity, because no debugger is soldered to its board.
    #[test]
    fn an_external_probe_st_route_takes_the_plans_facts_and_no_usb_filter() {
        let route = Programmer::StExternalProbe { family: StFamily::H7 };
        let onboard = Programmer::StlinkOnboard { family: StFamily::H7, probe_id: 0x374e };
        assert!(route.writes_over_a_probe(), "a probe route, so --via probe is already answered");
        assert_eq!(route.usb_identity(), None, "nothing is soldered on, so there is nothing to filter");
        assert_eq!(route.flash_base(), Ok(StFamily::H7.plan().flash_base));
        assert_eq!(route.required_format(), None, "a probe takes raw bytes");
        assert_eq!(route.units(64), onboard.units(64), "the same plan counts the same granule");
        assert!(route.description().contains("external"), "{}", route.description());
    }

    /// **EVERY FLAT FORMAT REACHES A BOOTLOADER VOLUME AS THE SAME UF2.** A `.bin`, Intel HEX,
    /// S-records and a linked ELF holding one image are wrapped once, at the flash base, with the
    /// family the bootloader checks.
    #[test]
    fn every_flat_format_reaches_a_bootloader_volume_as_the_same_uf2() {
        let code = stamped(700);
        let row = pico2();
        let volume = route_for(row, None).expect("the default route");
        let expected = crate::artifact::Format::Uf2 { family: RP2350_UF2_FAMILY }
            .render(&code, RP2_XIP_BASE);
        assert_eq!(expected.len(), 3 * UF2_BLOCK, "700 B is three blocks");
        let mut payload = Vec::new();
        for (index, block) in expected.chunks(UF2_BLOCK).enumerate() {
            let field =
                |at: usize| u32::from_le_bytes(block[at..at + 4].try_into().expect("a word"));
            let number = u32::try_from(index).expect("a small index");
            assert_eq!(
                [field(0), field(4), field(8), field(12), field(16)],
                [0x0A32_4655, 0x9E5D_5157, 0x2000, RP2_XIP_BASE + 256 * number, 256],
                "block {index}: magic, family flag, its address, and a FULL 256 B payload"
            );
            assert_eq!(
                [field(20), field(24), field(28), field(508)],
                [number, 3, RP2350_UF2_FAMILY, 0x0AB1_6F30],
                "block {index}: its index, the count, the family, the end magic"
            );
            payload.extend_from_slice(&block[32..32 + 256]);
        }
        assert_eq!(&payload[..code.len()], &code[..], "the payload is the image");
        assert!(payload[code.len()..].iter().all(|&byte| byte == 0), "then zero-filled to the page");
        let files = [
            ("image.bin", code.clone()),
            ("image.hex", crate::artifact::Format::IntelHex.render(&code, RP2_XIP_BASE)),
            ("image.s19", crate::artifact::Format::SRecord.render(&code, RP2_XIP_BASE)),
            ("image.elf", linked_elf(&[(RP2_XIP_BASE, &code)])),
        ];
        for (name, contents) in files {
            let path = image_file("flat-formats", name, &contents);
            let prepared = prepare_image(&path, row, volume, &placed(row, volume))
                .unwrap_or_else(|why| panic!("{name}: {why}"));
            assert_eq!(prepared.bytes, expected, "{name} becomes the UF2 of its flat image");
            assert!(prepared.read.starts_with("700 B of "), "{name}: {}", prepared.read);
            assert!(prepared.wrapped.is_some(), "{name}: the wrap is reported");
            assert!(
                wrap_for_route(volume, &prepared.bytes).is_none(),
                "{name}: and a UF2 is never wrapped a second time"
            );
        }
    }

    /// A linked RV32 program, entered at `entry`, with one `PT_LOAD` at each `(address, bytes)`.
    fn riscv_elf(entry: u32, segments: &[(u32, &[u8])]) -> Vec<u8> {
        let mut elf = linked_elf(segments);
        elf[18..20].copy_from_slice(&243u16.to_le_bytes());
        elf[24..28].copy_from_slice(&entry.to_le_bytes());
        elf
    }

    /// **AN ELF FOR AN ESPRESSIF CHIP IS LAID OUT AS THE IMAGE ITS ROM BOOTS**: the direct-boot word
    /// twice, then the program at its place in the flash, written from offset 0. A `.bin` is written
    /// as it is, and a program the ROM could not boot is refused, naming the rule it breaks.
    #[test]
    fn an_elf_for_an_espressif_chip_is_laid_out_as_the_image_its_rom_boots() {
        let route = Programmer::EspRomSerial { chip: &lamella_esp_chip::ESP32_C6, flash: C6_DEVKITC_1_FLASH };
        let row = Programming { board: "espressif-esp32-c6-devkitc-1", aot_target: None, programmer: route, alternate: None };
        let placement = placed(&row, route);
        assert_eq!(placement.base(), 0);
        let jump: &[u8] = &[0x6F, 0, 0, 0];
        let path = image_file("esp-elf", "program.elf", &riscv_elf(0x4200_0008, &[(0x4200_0008, jump)]));
        let prepared = prepare_image(&path, &row, route, &placement).expect("a direct-boot program is taken");
        assert_eq!(prepared.bytes, [0x1D, 0x04, 0xDB, 0xAE, 0x1D, 0x04, 0xDB, 0xAE, 0x6F, 0, 0, 0]);
        assert_eq!(prepared.read, "12 B of ELF, laid out as the ESP32-C6's direct-boot image");
        let raw = image_file("esp-bin", "image.bin", &prepared.bytes);
        assert_eq!(prepare_image(&raw, &row, route, &placement).expect("a .bin of it is taken").bytes, prepared.bytes);
        let three = jump.repeat(3);
        let elsewhere = image_file("esp-entry", "program.elf", &riscv_elf(0x4200_0010, &[(0x4200_0008, &three)]));
        let refused = prepare_image(&elsewhere, &row, route, &placement).unwrap_err();
        assert!(refused.contains("0x42000010") && refused.contains("ESP32-C6"), "{refused}");
    }

    /// **A LINKED PROGRAM THAT THIS BUILD CANNOT START ON A BOARD IS REFUSED, AND THE REFUSAL NAMES THE FILE TO GIVE IT**: an
    /// ESP-IDF project leaves an `.elf` beside the `.bin` that its bootloader starts, on every Espressif board.
    #[test]
    fn an_elf_that_an_espressif_board_does_not_start_is_refused_naming_the_bin() {
        for (row, route, chip) in espressif_routes() {
            let boot = chip.boot.expect("a routed chip boots");
            let (window, ram) = (boot.flash_window.base, boot.image_ram.base);
            let elf = riscv_elf(ram, &[(window + 0x20, &[0x11; 32]), (ram, &[0x13, 0, 0, 0])]);
            let path = image_file("esp-idf-elf", &format!("{}.elf", row.board), &elf);
            let why = prepare_image(&path, row, route, &placed(row, route)).map(|_| ()).expect_err("no image for this chip's ROM");
            for part in [chip.name, "is written from its .bin file, not from its .elf"] {
                assert!(why.contains(part), "{}: {part}: {why}", row.board);
            }
        }
    }

    /// **AN ELF FOR THE ESP32-S31-Function-CoreBoard-1 IS LAID OUT BEHIND THE CHIP's FIRST STAGE**, as
    /// one image from flash offset `0x2000`, exactly as the image builder lays it out for the board's
    /// flash. The image starts with the first stage, an image the ROM loads, whose header carries the
    /// board's flash: DIO, 16 MB and the code `0xF` for 80 MHz. The direct-boot word twice and then
    /// the program follow from flash offset `0x3000`.
    #[test]
    fn an_elf_for_the_s31_coreboard_is_laid_out_behind_its_first_stage() {
        let row = programmer_for("espressif-esp32-s31-function-coreboard-1").expect("the S31 CoreBoard is routed");
        let route = row.programmer;
        let placement = placed(row, route);
        assert_eq!(placement.base(), 0x2000);
        let jump: &[u8] = &[0x6F, 0, 0, 0];
        let elf = riscv_elf(0x4000_3008, &[(0x4000_3008, jump)]);
        let path = image_file("esp-s31-elf", "program.elf", &elf);
        let prepared = prepare_image(&path, row, route, &placement).expect("a program in place is taken");
        let form = lamella_esp_image::Form::InPlace(S31_COREBOARD_1_FLASH);
        let built = lamella_esp_image::build(&lamella_esp_chip::ESP32_S31, &elf, form).expect("the builder lays it out");
        assert_eq!(prepared.bytes, built.bytes);
        assert_eq!(&prepared.bytes[..4], &[0xE9, 0x01, 0x02, 0x4F]);
        assert_eq!(&prepared.bytes[0x1000..0x100C], &[0x1D, 0x04, 0xDB, 0xAE, 0x1D, 0x04, 0xDB, 0xAE, 0x6F, 0, 0, 0]);
        assert_eq!(
            prepared.read,
            format!("{} B of ELF, laid out behind the ESP32-S31's first stage", prepared.bytes.len())
        );
    }

    /// An image in Espressif's format, as an application's or a bootloader's `.bin` file holds it, for the
    /// chip whose number is `chip_id`: the header, which gives `entry`, each segment with its load address,
    /// the checksum and the appended SHA-256.
    fn esp_image(chip_id: u16, entry: u32, segments: &[(u32, &[u8])]) -> Vec<u8> {
        let mut image = vec![0xE9, u8::try_from(segments.len()).unwrap(), 0x02, 0x4F];
        image.extend(entry.to_le_bytes());
        image.extend([0xEE, 0, 0, 0]);
        image.extend(chip_id.to_le_bytes());
        image.extend([0, 0, 0, 0xFF, 0xFF, 0, 0, 0, 0, 1]);
        for (address, bytes) in segments {
            assert_eq!(bytes.len() % 4, 0, "a segment is whole words");
            image.extend(address.to_le_bytes());
            image.extend(u32::try_from(bytes.len()).unwrap().to_le_bytes());
            image.extend(*bytes);
        }
        while image.len() % 16 != 15 {
            image.push(0);
        }
        image.push(segments.iter().flat_map(|(_, bytes)| bytes.iter()).fold(0xEF, |sum, byte| sum ^ byte));
        let digest = lamella_pe::sha256::sha256(&image);
        image.extend(digest);
        image
    }

    /// Each board of an Espressif chip that has routes, with its routes and its chip.
    fn espressif_routes() -> Vec<(&'static Programming, Programmer, &'static lamella_esp_chip::EspChip)> {
        PROGRAMMING
            .iter()
            .flat_map(|row| std::iter::once(row.programmer).chain(row.alternate).map(move |route| (row, route)))
            .filter_map(|(row, route)| route.esp_chip().map(|chip| (row, route, chip)))
            .collect()
    }

    /// **A PROGRAM THAT A BOOTLOADER STARTS IS TAKEN AS ONE**, on every Espressif route. An ESP-IDF application has
    /// segments that run in the window through which the cache reads the flash, which a bootloader maps before
    /// it starts the program. The ROM maps nothing. So the write finds the program's place in the board's flash,
    /// and what is said of the file says what starts it.
    #[test]
    fn a_program_that_a_bootloader_starts_is_taken_as_one() {
        let mut asked = 0;
        for (row, route, chip) in espressif_routes() {
            let boot = chip.boot.expect("a routed chip boots");
            let window = boot.flash_window.base;
            let application = esp_image(boot.chip_id, boot.image_ram.base, &[(window + 0x20, &[0x11; 32]), (boot.image_ram.base, &[0x22; 16])]);
            let path = image_file("esp-application", &format!("{}.bin", row.board), &application);
            let prepared = prepare_image(&path, row, route, &placed(row, route)).expect("a bootloader starts it");
            assert_eq!(prepared.bytes, application, "{}", row.board);
            assert!(prepared.read.ends_with("(a program that a bootloader starts)"), "{}: {}", row.board, prepared.read);
            assert!(goes_into_a_partition(&prepared, route), "{}", row.board);
            asked += 1;
        }
        assert!(asked >= 4, "only {asked} Espressif routes were asked");
    }

    /// **AN IMAGE FOR ANOTHER CHIP IS REFUSED BY THE NUMBER ITS HEADER GIVES**, before anything is opened: the
    /// ROM looks at that number and starts no image for another chip.
    #[test]
    fn an_image_for_another_espressif_chip_is_refused_by_its_number() {
        for (row, route, chip) in espressif_routes() {
            let boot = chip.boot.expect("a routed chip boots");
            let other = lamella_esp_chip::CHIPS.iter().find(|other| other.name != chip.name).expect("the table has more than one chip");
            let number = other.boot.expect("the other chip boots").chip_id;
            let ram = boot.image_ram.base;
            let path = image_file("esp-other-chip", &format!("{}.bin", row.board), &esp_image(number, ram, &[(ram, &[0x13, 0, 0, 0])]));
            let why = prepare_image(&path, row, route, &placed(row, route)).map(|_| ()).expect_err("an image for another chip");
            for part in [chip.name, other.name, "nothing was written"] {
                assert!(why.contains(part), "{}: {part}: {why}", row.board);
            }
        }
    }

    /// **BYTES THAT NO ROM STARTS ARE REFUSED**, before anything is opened: a file that begins with neither an
    /// image's header nor, on a chip whose ROM has a direct boot, the two words that select it. An image that
    /// the ROM loads is taken as it is, with whatever follows it.
    #[test]
    fn bytes_that_no_rom_starts_are_refused_and_an_image_the_rom_loads_is_taken() {
        for (row, route, chip) in espressif_routes() {
            let boot = chip.boot.expect("a routed chip boots");
            let path = image_file("esp-no-image", &format!("{}.bin", row.board), &[1, 2, 3, 4]);
            let why = prepare_image(&path, row, route, &placed(row, route)).map(|_| ()).expect_err("no image");
            assert!(why.contains(chip.name) && why.contains("nothing was written"), "{}: {why}", row.board);
            let ram = boot.image_ram.base;
            let mut image = esp_image(boot.chip_id, ram, &[(ram, &[0x13, 0, 0, 0])]);
            image.extend([0xFF, 0xFF, 0x5A, 0x5A]);
            let path = image_file("esp-rom-image", &format!("{}.bin", row.board), &image);
            let prepared = prepare_image(&path, row, route, &placed(row, route)).expect("the ROM loads it");
            assert_eq!(prepared.bytes, image, "{}", row.board);
            assert!(!prepared.read.contains("bootloader") && !goes_into_a_partition(&prepared, route), "{}", row.board);
        }
    }

    /// Over the probe route an ELF is its flat image, because a probe takes raw bytes.
    #[test]
    fn over_a_probe_an_elf_is_its_flat_image() {
        let code = stamped(700);
        let path = image_file("elf-probe", "image.elf", &linked_elf(&[(RP2_XIP_BASE, &code)]));
        let row = pico2();
        let probe = route_for(row, Some("probe")).expect("the probe route");
        let prepared = prepare_image(&path, row, probe, &placed(row, probe))
            .expect("an ELF is taken");
        assert_eq!(prepared.bytes, code);
        assert_eq!(prepared.wrapped, None);
    }

    /// An ELF linked for another part's address is refused, and the refusal names both addresses.
    #[test]
    fn an_elf_linked_for_another_address_is_refused_naming_both() {
        let elf = linked_elf(&[(0x0800_0000, &stamped(700))]);
        let path = image_file("elf-base", "image.elf", &elf);
        let row = pico2();
        let volume = route_for(row, None).expect("the default route");
        let error = prepare_image(&path, row, volume, &placed(row, volume))
            .expect_err("not this part's address");
        assert!(error.contains("0x08000000") && error.contains("0x10000000"), "{error}");
    }

    /// An RP2350 ELF with no boot block is refused on the volume route exactly as on the probe
    /// route.
    #[test]
    fn an_unstamped_elf_is_refused_on_both_routes() {
        let elf = linked_elf(&[(RP2_XIP_BASE, &[0u8; 700])]);
        let path = image_file("elf-stamp", "image.elf", &elf);
        let row = pico2();
        for via in [None, Some("probe")] {
            let route = route_for(row, via).expect("a route");
            let error = prepare_image(&path, row, route, &placed(row, route))
                .expect_err("no boot block");
            assert!(error.contains("PICOBIN"), "{via:?}: {error}");
        }
    }

    /// **ONE SEGMENT PAST THE FLASH STRETCHES AN ELF ACROSS THE GAP**, so the image is refused by
    /// the board's flash size on both routes, naming where it ends and what the board holds.
    #[test]
    fn an_elf_with_a_segment_past_the_flash_is_refused_by_the_boards_flash_size() {
        let code = stamped(700);
        let data = [0xAA_u8; 16];
        let elf = linked_elf(&[(RP2_XIP_BASE, &code), (RP2_XIP_BASE + 0x40_0000, &data)]);
        let path = image_file("elf-fit", "image.elf", &elf);
        let row = pico2();
        for via in [None, Some("probe")] {
            let route = route_for(row, via).expect("a route");
            let error = prepare_image(&path, row, route, &placed(row, route))
                .expect_err("larger than the flash");
            assert!(error.contains("0x10400010"), "{via:?}: where it ends: {error}");
            assert!(error.contains("4194304 B of flash"), "{via:?}: what the board holds: {error}");
            assert!(error.contains("load address in RAM"), "{via:?}: the likely cause: {error}");
        }
    }

    /// A `.uf2` is copied to a volume byte for byte. Over a probe it is the image its blocks for
    /// the board's chip family hold, laid out flat, with the padding its writer gave the last page.
    #[test]
    fn a_uf2_is_copied_to_a_volume_as_it_stands_and_read_to_its_image_over_a_probe() {
        let code = stamped(300);
        let uf2 = crate::artifact::Format::Uf2 { family: RP2350_UF2_FAMILY }
            .render(&code, RP2_XIP_BASE);
        let path = image_file("uf2", "image.uf2", &uf2);
        let row = pico2();
        let volume = route_for(row, None).expect("the default route");
        let prepared = prepare_image(&path, row, volume, &placed(row, volume))
            .expect("what a volume takes");
        assert_eq!(prepared.bytes, uf2);
        assert_eq!(prepared.wrapped, None);
        let probe = route_for(row, Some("probe")).expect("the probe route");
        let prepared = prepare_image(&path, row, probe, &placed(row, probe))
            .expect("a probe takes the image the file holds");
        let mut image = code;
        image.resize(512, 0);
        assert_eq!(prepared.bytes, image);
        assert_eq!(prepared.read, "512 B of UF2");
        assert_eq!(prepared.wrapped, None);
    }

    /// A region of `sectors` sectors for the Pico 2 W, placed `at` bytes into its flash, written as
    /// `name` in `test`'s scratch folder with its record and its notice beside it.
    fn region_file(test: &str, name: &str, at: u32, sectors: usize) -> std::path::PathBuf {
        let mut bytes = vec![0xFF; sectors * 0x1000];
        bytes[..4].copy_from_slice(b"LWFD");
        let digest = |bytes: &[u8]| crate::manifest::hex(lamella_pe::sha256::sha256(bytes));
        let path = image_file(test, name, &bytes);
        let record = format!(
            "{{\"schema\":1,\"kind\":\"flash-region\",\"board\":\"raspberrypi-pico-2-w\",\"device\":\"flash\",\
             \"base\":\"{at:#x}\",\"bytes\":{},\"sha256\":\"{}\",\"images\":[{{\"name\":\"directory\",\"offset\":0,\
             \"bytes\":4,\"sha256\":\"{}\"}}],\"notices\":[\"LICENSE.RP\"]}}",
            bytes.len(),
            digest(&bytes),
            digest(b"LWFD")
        );
        std::fs::write(crate::manifest::path_for(&path), record).expect("the record");
        std::fs::write(path.with_file_name("LICENSE.RP"), "license").expect("the notice");
        path
    }

    /// The Pico 2 W's row.
    fn pico2_w() -> &'static Programming {
        programmer_for("raspberrypi-pico-2-w").expect("raspberrypi-pico-2-w is routed")
    }

    /// **REGIONS ARE READ IN ORDER OF ADDRESS, BESIDE AN IMAGE OR ALONE, ON BOTH RP2350 ROUTES**: each
    /// its own span at the address its record and the board's facts give, nothing opened.
    #[test]
    fn regions_are_read_in_order_of_address_beside_an_image_or_alone_on_both_rp2350_routes() {
        let image = image_file("regions-order", "image.bin", &stamped(700));
        let files = [region_file("regions-order", "b.region.bin", 0x3C_1000, 1), region_file("regions-order", "a.region.bin", 0x3C_0000, 1)];
        let row = pico2_w();
        for via in [None, Some("probe")] {
            let route = route_for(row, via).expect("a route");
            assert!(route.writes_regions(), "{via:?}");
            let placement = placed(row, route);
            let prepared = prepare_image(&image, row, route, &placement).expect("the image");
            for beside in [Some(&prepared), None] {
                let read = prepare_regions(&files, row, route, &placement, beside).unwrap_or_else(|why| panic!("{via:?}: {why}"));
                let got: Vec<(&str, u32)> = read.iter().map(|file| (file.span.name.as_str(), file.span.base)).collect();
                assert_eq!(got, [("a.region.bin", 0x103C_0000), ("b.region.bin", 0x103C_1000)], "{via:?}");
            }
        }
        assert!(prepare_regions(&[], row, route_for(row, None).unwrap(), &placed(row, route_for(row, None).unwrap()), None).unwrap().is_empty());
    }

    /// **A REGION ON A ROUTE THAT WRITES NONE IS REFUSED** before any file is read: an RP2040's drive
    /// route, whose boot ROM this build writes no region through.
    #[test]
    fn a_region_on_a_route_that_writes_none_is_refused() {
        let row = programmer_for("raspberrypi-pico").expect("raspberrypi-pico is routed");
        let route = route_for(row, None).expect("its drive route");
        assert!(!route.writes_regions());
        let files = [std::path::PathBuf::from("no-such.region.bin")];
        let refusal = prepare_regions(&files, row, route, &placed(row, route), None).expect_err("refused");
        assert!(refusal.contains("only through an RP2350's probe or its BOOTSEL drive") && refusal.contains("raspberrypi-pico "), "{refusal}");
    }

    /// **TWO REGIONS THAT OVERLAP, OR A REGION THE IMAGE REACHES, ARE REFUSED**, naming both.
    #[test]
    fn regions_that_overlap_each_other_or_the_image_are_refused_naming_both() {
        let row = pico2_w();
        let files = [region_file("regions-overlap", "a.region.bin", 0x3C_0000, 2), region_file("regions-overlap", "b.region.bin", 0x3C_1000, 1)];
        let route = route_for(row, Some("probe")).expect("the probe route");
        let refusal = prepare_regions(&files, row, route, &placed(row, route), None).expect_err("they overlap");
        assert!(refusal.contains("a.region.bin lies from 0x103c0000 to 0x103c2000 and b.region.bin from 0x103c1000"), "{refusal}");
        let long = image_file("regions-overlap", "long.bin", &stamped(0x3C_0100));
        let region = [files[0].clone()];
        for via in [None, Some("probe")] {
            let route = route_for(row, via).expect("a route");
            let placement = placed(row, route);
            let prepared = prepare_image(&long, row, route, &placement).expect("the image fits the flash");
            let refusal = prepare_regions(&region, row, route, &placement, Some(&prepared)).expect_err("the image reaches it");
            assert!(refusal.contains("over a.region.bin from 0x103c0000"), "{via:?}: {refusal}");
        }
    }

    /// The block `numbered` as `number` of `count`, its other fields as they were.
    fn numbered(mut block: Vec<u8>, number: u32, count: u32) -> Vec<u8> {
        block[20..24].copy_from_slice(&number.to_le_bytes());
        block[24..28].copy_from_slice(&count.to_le_bytes());
        block
    }

    /// Over a probe, a UF2 for another chip is refused naming the board's chip family and the
    /// file's, and so is one with no boot block, as an image in any other format is.
    #[test]
    fn over_a_probe_a_uf2_for_another_chip_or_with_no_boot_block_is_refused() {
        let row = pico2();
        let probe = route_for(row, Some("probe")).expect("the probe route");
        let for_a_pico = crate::artifact::Format::Uf2 { family: RP2040_UF2_FAMILY }
            .render(&stamped(300), RP2_XIP_BASE);
        let path = image_file("uf2-family", "pico.uf2", &for_a_pico);
        let error = prepare_image(&path, row, probe, &placed(row, probe))
            .expect_err("another chip's image");
        assert!(error.starts_with(&path.display().to_string()), "names the file: {error}");
        assert!(error.contains("0xe48bff59") && error.contains("0xe48bff56"), "{error}");

        let unstamped = crate::artifact::Format::Uf2 { family: RP2350_UF2_FAMILY }
            .render(&[0u8; 700], RP2_XIP_BASE);
        let path = image_file("uf2-stamp", "unstamped.uf2", &unstamped);
        let error = prepare_image(&path, row, probe, &placed(row, probe))
            .expect_err("no boot block");
        assert!(error.contains("PICOBIN"), "{error}");
    }

    /// **A UF2 IS HELD TO THE BOARD'S ADDRESS AND FLASH BEFORE ITS IMAGE IS LAID OUT.** Two blocks
    /// nearly 4 GiB apart are refused by the board's flash size, with no memory taken for the gap,
    /// and an image for RAM by the address the board is written from.
    #[test]
    fn over_a_probe_a_uf2_is_held_to_the_boards_address_and_flash_before_it_is_laid_out() {
        let row = pico2();
        let probe = route_for(row, Some("probe")).expect("the probe route");
        let uf2 = |image: &[u8], base: u32| {
            crate::artifact::Format::Uf2 { family: RP2350_UF2_FAMILY }.render(image, base)
        };
        let mut apart = numbered(uf2(&stamped(256), RP2_XIP_BASE), 0, 2);
        apart.extend(numbered(uf2(&[0xAA; 256], 0xFFFF_FF00), 1, 2));
        let path = image_file("uf2-fit", "apart.uf2", &apart);
        let error = prepare_image(&path, row, probe, &placed(row, probe))
            .expect_err("larger than the flash");
        assert!(error.contains("this image is 4026531840 B"), "how long: {error}");
        assert!(error.contains("4194304 B of flash"), "what the board holds: {error}");

        let path = image_file("uf2-ram", "ram.uf2", &uf2(&stamped(256), 0x2000_0000));
        let error = prepare_image(&path, row, probe, &placed(row, probe))
            .expect_err("not where flash is written from");
        assert!(error.contains("0x20000000") && error.contains("0x10000000"), "{error}");
    }

    /// A board whose own route takes no UF2 has no chip family to check one against, so a `.uf2`
    /// is refused naming the board, before the file is read.
    #[test]
    fn a_uf2_for_a_board_that_takes_none_is_refused_naming_the_board() {
        let row = programmer_for("bbc-micro-bit-v2").expect("the micro:bit v2 is routed");
        let route = row.programmer;
        let path = std::env::temp_dir().join("lamella-flash-routes-no-such-file.uf2");
        let error = prepare_image(&path, row, route, &placed(row, route))
            .expect_err("no family to check it against");
        assert!(error.contains("bbc-micro-bit-v2"), "names the board: {error}");
        assert!(error.contains("--format hex"), "says what to build instead: {error}");
        assert!(!error.contains("os error"), "refused before the file is read: {error}");
    }

    /// Behind the Zero's bootloader a flat image has the flash the bootloader leaves, and the
    /// refusal of one byte more names the bootloader that holds the rest. Over it, the same image
    /// has the whole array.
    #[test]
    fn behind_the_zeros_bootloader_an_image_fits_what_the_bootloader_leaves() {
        let row = programmer_for("arduino-zero").expect("the Zero is routed");
        let route = row.programmer;
        let keep = placed(row, route);
        let over = placement::placement_for(row, route, placement::BootloaderChoice::Replace)
            .expect("the Zero states its bootloader");
        let (table, part) = catalog::resolve(row.board).expect("the Zero resolves");
        let array = usize::try_from(lamella_bsp_gen::fit::fit(&table, &part, 0).flash.bytes)
            .expect("a flash size");
        let window = array - 0x2000;

        let fits = image_file("zero-window", "fits.bin", &vec![0xA5; window]);
        let prepared = prepare_image(&fits, row, route, &keep).expect("exactly the window fits");
        assert_eq!(prepared.bytes.len(), window);

        let over_by_one = image_file("zero-window", "over.bin", &vec![0xA5; window + 1]);
        let error = prepare_image(&over_by_one, row, route, &keep).expect_err("one byte too many");
        assert!(error.contains("from 0x00002000"), "where it starts: {error}");
        assert!(
            error.contains("8192 B of it kept for the Arduino Zero Bootloader"),
            "what holds the rest: {error}"
        );
        assert!(error.contains("-- 1 B too many"), "by how much: {error}");
        prepare_image(&over_by_one, row, route, &over)
            .expect("over the bootloader, the whole array is the image's");
    }

    /// On a board that keeps its bootloader, an image linked for the start of flash is refused
    /// naming `--replace-bootloader`, and one linked to sit behind the bootloader is refused by
    /// `--replace-bootloader` naming the write that keeps it. Each is taken where it was linked.
    #[test]
    fn an_image_linked_for_the_other_layout_is_refused_naming_the_option_that_takes_it() {
        let row = programmer_for("arduino-zero").expect("the Zero is routed");
        let route = row.programmer;
        let keep = placed(row, route);
        let over = placement::placement_for(row, route, placement::BootloaderChoice::Replace)
            .expect("the Zero states its bootloader");
        let code = [0x5A_u8; 700];
        let at_start = image_file(
            "zero-layouts",
            "start.hex",
            &crate::artifact::Format::IntelHex.render(&code, 0x0),
        );
        let behind = image_file(
            "zero-layouts",
            "behind.hex",
            &crate::artifact::Format::IntelHex.render(&code, 0x2000),
        );

        let error = prepare_image(&at_start, row, route, &keep).expect_err("it replaces it");
        assert!(
            error.contains("0x00000000") && error.contains("0x00002000"),
            "both addresses: {error}"
        );
        assert!(error.contains("--replace-bootloader writes it"), "the option: {error}");
        assert!(error.contains("Arduino Zero Bootloader"), "what it replaces: {error}");
        prepare_image(&behind, row, route, &keep).expect("linked to sit behind it");

        let error = prepare_image(&behind, row, route, &over).expect_err("linked to keep it");
        assert!(error.contains("Without --replace-bootloader"), "the write that keeps it: {error}");
        prepare_image(&at_start, row, route, &over).expect("linked for the start of flash");
    }

    /// **THE SIZE REFUSAL BINDS ONLY WHERE A BOARD STATES ITS FLASH**, so every routed board must.
    #[test]
    fn every_routed_board_states_the_flash_an_image_must_fit() {
        let unstated: Vec<&str> = PROGRAMMING
            .iter()
            .filter(|row| {
                let (table, part) =
                    catalog::resolve(row.board).expect("every routed board resolves");
                matches!(
                    lamella_bsp_gen::fit::fit(&table, &part, 1).flash_fit,
                    lamella_bsp_gen::fit::Fit::Unknown { .. }
                )
            })
            .map(|row| row.board)
            .collect();
        assert!(unstated.is_empty(), "these routed boards state no flash size: {unstated:?}");
    }

    #[test]
    fn a_boards_own_debugger_is_found_without_asking_and_an_external_probe_is_not_a_rival() {
        for onboard in [Programmer::MicrobitV1Daplink, Programmer::MicrobitV2Daplink] {
            assert!(
                onboard.usb_identity().is_some(),
                "an on-board debugger resolves within its own vendor/product, so nothing else \
                 attached can compete with it"
            );
        }
        assert_eq!(
            Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true }.usb_identity(),
            None,
            "a Pico's probe is external by definition; refusing several is the same policy with \
             nothing to filter on"
        );
    }

    #[test]
    fn the_selector_that_does_not_belong_to_the_route_is_refused() {
        let volume = Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        };
        let probe = Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true };

        let error =
            selector_for(volume, Some("SERIAL00"), None, None).expect_err("a drive is not a probe");
        assert!(
            error.contains("--volume"),
            "and it names the option that IS right: {error}"
        );

        let error = selector_for(probe, None, Some("D:"), None).expect_err("a probe is not a drive");
        assert!(
            error.contains("--probe"),
            "and it names the option that IS right: {error}"
        );

        assert_eq!(
            selector_for(volume, None, Some("D:"), None).expect("a drive on a volume route"),
            Some("D:".to_owned())
        );
        assert_eq!(
            selector_for(probe, Some("SERIAL00"), None, None).expect("a serial on a probe route"),
            Some("SERIAL00".to_owned())
        );
        assert_eq!(
            selector_for(volume, None, None, None).expect("neither is fine"),
            None
        );
    }

    /// **EVERY BOARD TAKES THE REQUESTS ITS WRITERS MAKE.** A write that names nothing takes the
    /// board's own route. A write that names a probe by its serial, as the debugger's writer and
    /// reader, a run's image and `lamella flash --probe` do, takes the board's route over a probe:
    /// its own, or the one it offers beside a drive or a system bootloader. On an Espressif board whose
    /// one route is the chip's ROM the serial names the controller that the route goes through. Any other
    /// board refuses it. And the word that selects a board's second route selects that route.
    #[test]
    fn every_board_takes_the_requests_its_writers_make() {
        for row in PROGRAMMING {
            assert_eq!(route_for(row, None), Ok(row.programmer), "{}: nothing named", row.board);
            let by_a_serial = std::iter::once(row.programmer)
                .chain(row.alternate)
                .find(|route| route.writes_over_a_probe())
                .or(row.programmer.esp_chip().map(|_| row.programmer));
            let named = route_for_request(row, None, Some("E6640000000000A1"), None, None);
            match by_a_serial {
                Some(route) => assert_eq!(named, Ok(route), "{}: a probe named", row.board),
                None => assert!(named.is_err(), "{}: a probe named on a board with no route over one", row.board),
            }
            if let Some(alternate) = row.alternate {
                assert_eq!(
                    route_for(row, Some(selecting_word(alternate))),
                    Ok(alternate),
                    "{}: --via {}",
                    row.board,
                    selecting_word(alternate)
                );
            }
        }
    }

    /// **A PROBE NAMED BY ITS SERIAL TAKES THE PROBE ROUTE ON A BOARD WHOSE OWN ROUTE IS ITS
    /// BOOTLOADER DRIVE, AND NOTHING ELSE TAKES IT WITHOUT `--via`.** The serial names the probe,
    /// and so the board wired to it. `--via probe` still takes it, and `--via volume` with a probe
    /// named is refused, saying what to leave out.
    #[test]
    fn a_probe_named_by_its_serial_takes_the_probe_route_and_nothing_else_does() {
        let pico = programmer_for("raspberrypi-pico-2").expect("the Pico 2");
        let ask = |via, probe, volume| route_for_request(pico, via, probe, volume, None);
        let (drive, probe_route) = (pico.programmer, pico.alternate.expect("a probe route"));
        let serial = Some("E6614103E7000000");

        assert_eq!(ask(None, serial, None), Ok(probe_route), "named alone");
        assert_eq!(ask(None, Some("probe:E6614103E7000000"), None), Ok(probe_route), "by its id");
        assert_eq!(ask(None, None, None), Ok(drive), "nothing named: the drive");
        assert_eq!(ask(Some(" "), None, None), Ok(drive), "a blank --via is no --via");
        assert_eq!(ask(None, None, Some("D:")), Ok(drive), "a drive named");
        assert_eq!(ask(Some("probe"), serial, None), Ok(probe_route));
        assert_eq!(ask(Some("probe"), None, None), Ok(probe_route));

        assert_eq!(ask(Some("volume"), None, None), Ok(drive), "--via volume alone: the drive");
        let error = ask(Some("volume"), serial, None).expect_err("a probe and --via volume");
        assert_eq!(
            error,
            "--probe names a debug probe, and --via volume sends this write to the bootloader \
             drive: two routes, where a write takes one.\n\n\
             Leave out --via volume to write over the probe, or leave out --probe to write to the \
             bootloader drive."
        );
        let error = selector_for(drive, serial, None, None).expect_err("a probe on the drive");
        assert!(error.contains("--volume <name>"), "the drive's own option: {error}");
        assert!(error.contains("leave out --via volume to write over the probe"), "{error}");

        let empty = ask(None, Some(""), None).expect("the probe route");
        let error = selector_for(empty, Some(""), None, None).expect_err("names nothing");
        assert!(error.contains("--probe was given no serial number"), "{error}");
    }

    /// A board whose own route is already a probe keeps it when a probe is named, and the serial
    /// says which probe; a board whose own route is a system bootloader over DFU takes its probe
    /// route the way a drive board does.
    #[test]
    fn a_probe_named_keeps_a_probe_route_and_leaves_a_dfu_route_for_its_probe() {
        let microbit = programmer_for("bbc-micro-bit-v2").expect("the micro:bit v2");
        assert!(microbit.programmer.writes_over_a_probe(), "its own route is its DAPLink");
        let named = route_for_request(microbit, None, Some("9906360200052833"), None, None);
        assert_eq!(named, Ok(microbit.programmer));

        let giga = programmer_for("arduino-giga-r1-wifi").expect("the GIGA R1 WiFi");
        assert!(matches!(giga.programmer, Programmer::StDfu { .. }), "its own route is DFU");
        let ask = |probe, device| route_for_request(giga, None, probe, None, device);
        assert_eq!(ask(Some("SERIAL00"), None), Ok(giga.alternate.expect("a probe route")));
        assert_eq!(ask(None, Some("SERIAL01")), Ok(giga.programmer));
    }

    /// **THE STM32F0 BOARDS ARE WRITTEN THROUGH THEIR OWN ST-LINK, BY THE F0 PLAN**, the write the
    /// debugger takes for them too. Each row names the ST-LINK generation its board's file states: a
    /// V2-1 on the NUCLEO-F091RC, and a V2 on the STM32072B-EVAL (UM1714).
    #[test]
    fn the_f0_boards_are_written_through_their_own_st_link_by_the_f0_plan() {
        for (board, probe_id) in [
            ("st-nucleo-f091rc", lamella_stlink::product_id::V2_1),
            ("st-stm32072b-eval", lamella_stlink::product_id::V2),
        ] {
            let row = programmer_for(board).unwrap_or_else(|_| panic!("{board} has no row"));
            assert_eq!(
                row.programmer,
                Programmer::StlinkOnboard { family: StFamily::F0, probe_id },
                "{board}"
            );
            assert_eq!(row.alternate, None, "{board} has one route");
        }
    }

    /// **THE STM32F4 BOARDS ARE WRITTEN THROUGH THEIR OWN ST-LINK, BY THE F4 PLAN**, the write the
    /// debugger takes for them too. All three boards carry an ST-LINK that enumerates as the V2-1
    /// (`0483:374b`): the two Nucleo-144 boards' V2-1 (UM1974), and the Discovery's V2-B, a V2-1 by
    /// its USB identity.
    #[test]
    fn the_f4_boards_are_written_through_their_own_st_link_by_the_f4_plan() {
        for board in ["st-nucleo-f429zi", "st-nucleo-f439zi", "st-stm32f429i-disco"] {
            let row = programmer_for(board).unwrap_or_else(|_| panic!("{board} has no row"));
            assert_eq!(
                row.programmer,
                Programmer::StlinkOnboard {
                    family: StFamily::F4,
                    probe_id: lamella_stlink::product_id::V2_1,
                },
                "{board}"
            );
            assert_eq!(row.alternate, None, "{board} has one route");
            assert_eq!(row.aot_target, None, "{board}");
        }
    }

    /// **A PROBE NAMED WITH A DRIVE OR A BOOTLOADER ASKS FOR TWO ROUTES**, and a probe named for a
    /// board with no probe route cannot write it; both are refused before anything is opened, each
    /// saying what to leave out.
    #[test]
    fn a_probe_named_with_another_route_or_for_a_board_without_one_is_refused() {
        let pico = programmer_for("raspberrypi-pico-2").expect("the Pico 2");
        let ask = |volume, device| route_for_request(pico, None, Some("SERIAL00"), volume, device);
        let error = ask(Some("D:"), None).expect_err("a probe and a drive");
        assert_eq!(
            error,
            "--probe names a debug probe, and --volume names a bootloader drive: two routes, where \
             a write takes one.\n\n\
             Leave out --volume to write over the probe, or leave out --probe to write to the \
             bootloader drive."
        );
        let error = ask(None, Some("SERIAL01")).expect_err("a probe and a bootloader");
        assert_eq!(
            error,
            "--probe names a debug probe, and --dfu names a system bootloader over USB DFU, which \
             raspberrypi-pico-2 does not have.\n\n\
             Leave out --dfu, and the write goes over the probe --probe names."
        );

        let drive_only = Programming {
            board: "raspberrypi-pico-2",
            aot_target: None,
            programmer: Programmer::Uf2Volume { family: RP2350_UF2_FAMILY, base: RP2_XIP_BASE },
            alternate: None,
        };
        let error = route_for_request(&drive_only, None, Some("SERIAL00"), None, None);
        let error = error.expect_err("no probe route");
        assert!(error.starts_with("raspberrypi-pico-2 has no probe route in this build"), "{error}");
        assert!(error.contains("Leave out --probe to write it that way."), "{error}");
        let error = route_for_request(&drive_only, None, Some("SERIAL00"), Some("D:"), None);
        assert!(error.expect_err("and with a drive").starts_with("raspberrypi-pico-2 has no probe route"));
        let error = route_for_request(&drive_only, Some("volume"), Some("SERIAL00"), None, None);
        assert!(error.expect_err("--via volume").ends_with("so leave out --probe."));
        let unnamed = route_for_request(&drive_only, None, None, None, None);
        assert_eq!(unnamed, Ok(drive_only.programmer));
    }

    /// **`--probe` WITH `--via volume` IS REFUSED ON EVERY BOARD, EACH SAYING WHAT TO LEAVE OUT**:
    /// `--via volume` asks for the board's drive or bootloader and `--probe` for a probe. On a
    /// board whose own route is a probe, `--via volume` is refused alone, and with `--probe` the
    /// pair is refused saying the board has no drive and to leave out `--via volume`. A `--volume`
    /// drive named for such a board is refused the same way, and on a board whose bootloader is DFU
    /// the refusal says where `--via volume` sends the write and which option to leave out.
    #[test]
    fn a_probe_with_via_volume_is_refused_on_every_board_saying_what_to_leave_out() {
        let microbit = programmer_for("bbc-micro-bit-v2").expect("the micro:bit v2");
        let error = route_for_request(microbit, Some("volume"), Some("SERIAL00"), None, None)
            .expect_err("a probe and --via volume on a probe board");
        assert_eq!(
            error,
            "--probe names a debug probe, and --via volume asks for a bootloader drive, which \
             bbc-micro-bit-v2 does not have: its own route is a probe.\n\n\
             Leave out --via volume, and the write goes over the probe --probe names."
        );
        let error = route_for_request(microbit, None, Some("SERIAL00"), Some("D:"), None)
            .expect_err("a probe and a drive on a probe board");
        assert_eq!(
            error,
            "--probe names a debug probe, and --volume names a bootloader drive, which \
             bbc-micro-bit-v2 does not have.\n\n\
             Leave out --volume, and the write goes over the probe --probe names."
        );
        let giga = programmer_for("arduino-giga-r1-wifi").expect("the GIGA R1 WiFi");
        let error = route_for_request(giga, Some("volume"), Some("SERIAL00"), None, None)
            .expect_err("a probe and --via volume on a DFU board");
        let dfu = "the part's system bootloader over USB DFU";
        assert!(error.contains(&format!("--via volume sends this write to {dfu}")), "{error}");
        assert!(error.ends_with(&format!("or leave out --probe to write to {dfu}.")), "{error}");
        let error = route_for_request(giga, None, Some("SERIAL00"), None, Some("SERIAL01"))
            .expect_err("a probe and its bootloader on a DFU board");
        let leave_out = "Leave out --dfu to write over the probe, or leave out --probe";
        assert!(error.contains(leave_out), "{error}");
        for board in PROGRAMMING {
            assert!(
                route_for_request(board, Some("volume"), Some("SERIAL00"), None, None).is_err(),
                "{}: --probe with --via volume",
                board.board
            );
            assert_eq!(
                route_for_request(board, Some("volume"), None, None, None),
                route_for(board, Some("volume")),
                "{}: --via volume alone selects what route_for selects",
                board.board
            );
        }
    }

    /// **`--via volume` ASKS FOR THE BOARD's DRIVE, OR ITS SYSTEM BOOTLOADER OVER USB DFU**, and a board
    /// that has neither refuses it, naming the routes it has, whether it has one route or two: a
    /// write the reader sent to a drive never goes over a probe instead.
    #[test]
    fn via_volume_is_refused_on_every_board_without_a_drive_naming_the_routes_it_has() {
        let (mut taken, mut refused) = (0, 0);
        for row in PROGRAMMING {
            let routes: Vec<Programmer> = std::iter::once(row.programmer).chain(row.alternate).collect();
            let drive = routes.iter().copied().find(|route| matches!(route, Programmer::Uf2Volume { .. } | Programmer::StDfu { .. }));
            match (drive, route_for(row, Some("volume"))) {
                (Some(drive), Ok(route)) => {
                    assert_eq!(route, drive, "{}", row.board);
                    taken += 1;
                }
                (None, Err(error)) => {
                    let opening = format!("{} has no bootloader drive, so --via volume cannot be honored.\n\n", row.board);
                    assert!(error.starts_with(&opening), "{error}");
                    for route in &routes {
                        assert!(error.contains(route.description()), "{}: names {route:?}: {error}", row.board);
                    }
                    refused += 1;
                }
                (drive, answer) => panic!("{}: a drive {drive:?}, and --via volume answered {answer:?}", row.board),
            }
        }
        assert!(taken > 0 && refused > 0, "{taken} boards took the drive and {refused} refused it");
        let microbit = programmer_for("bbc-micro-bit-v2").expect("the micro:bit v2");
        assert_eq!(
            route_for(microbit, Some("volume")),
            Err(String::from(
                "bbc-micro-bit-v2 has no bootloader drive, so --via volume cannot be honored.\n\n\
                 Its one route is the board's on-board DAPLink probe, over SWD. Leave out --via, and the write \
                 goes that way."
            ))
        );
    }

    /// A system bootloader over DFU is neither a probe nor a drive, so neither of their options can
    /// name one, and each refusal names the option that can; `--dfu` names it, and names nothing
    /// on any other route.
    #[test]
    fn a_dfu_bootloader_is_named_by_its_own_option_and_by_no_other() {
        let dfu = Programmer::StDfu { family: StFamily::H7 };

        let error =
            selector_for(dfu, Some("SERIAL00"), None, None).expect_err("a bootloader is not a probe");
        assert!(error.contains("--dfu <serial-number>"), "and it names the option that IS right: {error}");

        let error = selector_for(dfu, None, Some("D:"), None).expect_err("a bootloader is not a drive");
        assert!(error.contains("--dfu <serial-number>"), "and it names the option that IS right: {error}");
        assert!(!error.contains("--probe"), "a probe's option names no bootloader: {error}");

        assert_eq!(
            selector_for(dfu, None, None, Some("SERIAL00")).expect("a serial on the DFU route"),
            Some("SERIAL00".to_owned())
        );
        assert_eq!(selector_for(dfu, None, None, None).expect("none named is fine"), None);

        let probe = Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true };
        let error =
            selector_for(probe, None, None, Some("SERIAL00")).expect_err("a probe is not a bootloader");
        assert!(error.contains("--probe <serial-number>"), "and it names the option that IS right: {error}");

        let volume = Programmer::Uf2Volume {
            family: RP2350_UF2_FAMILY,
            base: RP2_XIP_BASE,
        };
        let error =
            selector_for(volume, None, None, Some("SERIAL00")).expect_err("a drive is not a bootloader");
        assert!(error.contains("--volume <name>"), "and it names the option that IS right: {error}");
    }

    /// **A NAME GIVEN EMPTY IS REFUSED BY THE OPTION THAT TOOK IT, NOT READ AS NO NAME.** Read as no
    /// name, an empty serial falls through to `LAMELLA_PROBE_SERIAL` and then to the one probe
    /// attached ([`lamella_probe::Selector::named_or`]), so `--probe "$SERIAL"` with the variable
    /// unset wrote whatever board was attached.
    #[test]
    fn a_name_given_empty_is_refused_by_the_option_that_took_it() {
        let volume = Programmer::Uf2Volume { family: RP2350_UF2_FAMILY, base: RP2_XIP_BASE };
        let probe = Programmer::Rp2350Probe { base: RP2_XIP_BASE, block_erase: true };
        let dfu = Programmer::StDfu { family: StFamily::H7 };
        for empty in ["", "  "] {
            let error = selector_for(probe, Some(empty), None, None).expect_err("an empty probe");
            assert!(error.starts_with("--probe was given no serial number."), "{error}");
            let error = selector_for(volume, None, Some(empty), None).expect_err("an empty drive");
            assert!(error.starts_with("--volume was given no drive."), "{error}");
            let error = selector_for(dfu, None, None, Some(empty)).expect_err("an empty bootloader");
            assert!(error.starts_with("--dfu was given no serial number."), "{error}");
        }
        let error = selector_for(probe, Some("probe:"), None, None).expect_err("a probe's id with no serial");
        assert!(error.starts_with("--probe was given no serial number."), "{error}");
    }

    #[test]
    fn a_board_keeps_its_volume_route_unless_a_probe_is_asked_for() {
        let pico = PROGRAMMING
            .iter()
            .find(|r| r.board == "raspberrypi-pico-2")
            .expect("raspberrypi-pico-2 is listed");
        assert!(
            matches!(route_for(pico, None), Ok(Programmer::Uf2Volume { .. })),
            "no --via means the route needing no probe"
        );
        assert!(
            matches!(
                route_for(pico, Some("volume")),
                Ok(Programmer::Uf2Volume { .. })
            ),
            "and asking for it by name is the same route"
        );
        assert!(
            matches!(
                route_for(pico, Some("probe")),
                Ok(Programmer::Rp2350Probe { .. })
            ),
            "asking for a probe selects one"
        );
    }

    #[test]
    fn a_probe_route_that_does_not_exist_is_refused_rather_than_ignored() {
        let without: Vec<&Programming> = PROGRAMMING
            .iter()
            .filter(|row| row.alternate.is_none())
            .collect();
        assert!(
            !without.is_empty(),
            "some board in the table has one route only"
        );
        let mut already = 0;
        let mut genuinely = 0;
        for row in without {
            let error = route_for(row, Some("probe")).expect_err("no probe route on this board");
            assert!(
                error.contains(row.board),
                "the message names the board: {error}"
            );
            if row.programmer.writes_over_a_probe() {
                assert!(
                    error.contains("ALREADY a probe"),
                    "{} is written over a probe and the refusal must say so: {error}",
                    row.board
                );
                already += 1;
            } else {
                assert!(
                    error.contains("--via probe cannot be honored"),
                    "and says the request was refused: {error}"
                );
                genuinely += 1;
            }
        }
        assert!(already > 0, "no single-route board is written over a probe: {already}");
        assert_eq!(genuinely, 2, "another board without a probe route joined the table");
    }

    #[test]
    fn both_rp2040_picos_offer_the_probe_route_that_can_verify() {
        for board in ["raspberrypi-pico", "raspberrypi-pico-w"] {
            let row = PROGRAMMING
                .iter()
                .find(|r| r.board == board)
                .expect("listed");
            assert!(
                matches!(
                    route_for(row, Some("probe")),
                    Ok(Programmer::Rp2040Probe { .. })
                ),
                "{board} has a probe route"
            );
            assert!(
                matches!(route_for(row, None), Ok(Programmer::Uf2Volume { .. })),
                "{board} still defaults to the bootloader volume"
            );
        }
    }

    /// The two Pimoroni boards take the Pico 2's two routes: the bootloader drive by default, which
    /// checks the RP2350 family, and by `--via probe` the route that reads every byte back.
    ///
    /// **THE DIE IS THE PICO 2's AND THE PACKAGE IS NOT.** Both boards carry an RP2350B, the QFN-80
    /// that bonds 48 GPIO where the Pico 2's RP2350A bonds 30. The bootrom, the memory map and the
    /// boot block are the die's, so every fact a route states is the Pico 2's. The flash chip
    /// behind the part is the board's own, and an image is bounded by it rather than by the Pico 2's.
    #[test]
    fn both_pimoroni_pico_plus_2s_take_the_pico_2s_two_routes() {
        for board in ["pimoroni-pico-plus-2", "pimoroni-pico-plus-2-w"] {
            let row = programmer_for(board).unwrap_or_else(|refusal| panic!("{board}: {refusal}"));
            assert_eq!(
                route_for(row, None),
                Ok(Programmer::Uf2Volume {
                    family: RP2350_UF2_FAMILY,
                    base: RP2_XIP_BASE
                }),
                "{board}: the bootloader drive, which needs no probe"
            );
            assert!(
                matches!(
                    route_for(row, Some("probe")),
                    Ok(Programmer::Rp2350Probe { base: RP2_XIP_BASE, .. })
                ),
                "{board}: the probe route, which reads every byte back"
            );
            assert_eq!(uf2_family_for_board(board), Some(RP2350_UF2_FAMILY), "{board}");
            assert_eq!(row.aot_target, Some("rp2350"), "{board}: the die the backend builds for");
        }
    }

    /// **A PIMORONI BOARD's IMAGE IS BOUNDED BY ITS OWN 16 MB, NOT BY THE PICO 2's 4 MB.** An ELF
    /// that runs past 4 MB, which the Pico 2 refuses, fits; one that runs past 16 MB is refused on
    /// both routes, naming the flash the board states.
    #[test]
    fn a_pimoroni_boards_image_is_bounded_by_its_own_flash_and_not_the_pico_2s() {
        let code = stamped(700);
        let data = [0xAA_u8; 16];
        let past_4mb = linked_elf(&[(RP2_XIP_BASE, &code), (RP2_XIP_BASE + 0x40_0000, &data)]);
        let past_16mb = linked_elf(&[(RP2_XIP_BASE, &code), (RP2_XIP_BASE + 0x100_0000, &data)]);
        let fits = image_file("plus-2-fit", "fits.elf", &past_4mb);
        let over = image_file("plus-2-fit", "over.elf", &past_16mb);
        for board in ["pimoroni-pico-plus-2", "pimoroni-pico-plus-2-w"] {
            let row = programmer_for(board).unwrap_or_else(|refusal| panic!("{board}: {refusal}"));
            for via in [None, Some("probe")] {
                let route = route_for(row, via).expect("a route");
                prepare_image(&fits, row, route, &placed(row, route))
                    .unwrap_or_else(|why| panic!("{board} {via:?}: past 4 MB fits 16 MB: {why}"));
                let error = prepare_image(&over, row, route, &placed(row, route))
                    .expect_err("larger than the flash");
                assert!(error.contains("0x11000010"), "{board} {via:?}: where it ends: {error}");
                assert!(
                    error.contains("16777216 B of flash"),
                    "{board} {via:?}: what the board holds: {error}"
                );
                let over = if board.ends_with("-w") { 16 + 0x2000 } else { 16 };
                assert!(error.contains(&format!("-- {over} B too many")), "{board} {via:?}: by how much: {error}");
            }
        }
    }

    /// The Pimoroni Pico LiPo 2 and Pico LiPo 2 XL W, the two Adafruit Feather RP2350s and the two
    /// Adafruit Metro RP2350s, each with and without PSRAM, and the SparkFun IoT RedBoard - RP2350.
    const LIPO_2_AND_FEATHER_RP2350_BOARDS: [&str; 7] = [
        "pimoroni-pico-lipo-2",
        "pimoroni-pico-lipo-2-xl-w",
        "adafruit-feather-rp2350-hstx",
        "adafruit-feather-rp2350-hstx-psram",
        "adafruit-metro-rp2350",
        "adafruit-metro-rp2350-psram",
        "sparkfun-iot-redboard-rp2350",
    ];

    /// The two Pimoroni Pico LiPo 2s, the two Adafruit Feather RP2350s, the two Adafruit Metro
    /// RP2350s and the SparkFun IoT RedBoard - RP2350 take the Pico 2's two routes: the bootloader
    /// drive by default, which checks the RP2350 family, and by `--via probe` the route that reads
    /// every byte back.
    ///
    /// Each carries the Pico 2's die, the Pimoroni, Metro and SparkFun boards in its QFN-80 package
    /// and the two Feathers in its QFN-60, so the bootrom, the memory map and the boot block are the
    /// Pico 2's, and so is every fact a route states.
    #[test]
    fn the_pico_lipo_2s_and_the_feather_rp2350s_take_the_pico_2s_two_routes() {
        for board in LIPO_2_AND_FEATHER_RP2350_BOARDS {
            let row = programmer_for(board).unwrap_or_else(|refusal| panic!("{board}: {refusal}"));
            assert_eq!(
                route_for(row, None),
                Ok(Programmer::Uf2Volume {
                    family: RP2350_UF2_FAMILY,
                    base: RP2_XIP_BASE
                }),
                "{board}: the bootloader drive, which needs no probe"
            );
            assert!(
                matches!(
                    route_for(row, Some("probe")),
                    Ok(Programmer::Rp2350Probe { base: RP2_XIP_BASE, .. })
                ),
                "{board}: the probe route, which reads every byte back"
            );
            assert_eq!(uf2_family_for_board(board), Some(RP2350_UF2_FAMILY), "{board}");
            assert_eq!(aot_target_for(board), Ok("rp2350"), "{board}: built for, with an archive of its own");
        }
    }

    /// **A PROBE ROUTE ERASES BY 64 KiB BLOCK EXACTLY WHERE THE BOARD's DOCUMENTS NAME A FLASH PART
    /// THAT TAKES THE BLOCK ERASE.** Every RP2350 row's `block_erase` is checked against the part
    /// its board's facts name for the flash region, in that region's `part` field: true when it is
    /// such a part, false when it is not or the field is empty, unless a document the test names
    /// gives the part where the field does not.
    ///
    /// So a row cannot claim the block erase for a part nobody named, a note elsewhere in a facts
    /// file cannot change a row's answer, and a board whose facts come to name such a part cannot
    /// be left erasing a sector at a time.
    #[test]
    fn an_rp2350_rows_block_erase_follows_the_flash_part_its_board_names() {
        const TAKES_THE_BLOCK_ERASE: [&str; 2] = ["W25Q32RV", "W25Q128JV"];
        const NAMED_BY_A_DOCUMENT: [(&str, &str, &str); 7] = [
            ("raspberrypi-pico-2", "W25Q32RV", "the Pico 2 datasheet: flash (Winbond W25Q32RV)"),
            ("raspberrypi-pico-2-w", "W25Q32RV", "its schematic, RPI-PICO2W rev 2 sheet 1: U3 W25Q32RVXHJQ"),
            ("pimoroni-pico-plus-2", "W25Q128JV", "its schematic, sheet 2: U2 W25Q128JVPIQ"),
            ("pimoroni-pico-plus-2-w", "W25Q128JV", "its schematic, sheet 2: U2 W25Q128JVPIQ"),
            ("pimoroni-pico-lipo-2", "W25Q128JV", "its schematic, sheet 2: U2 W25Q128JVPIQ"),
            ("pimoroni-pico-lipo-2-xl-w", "W25Q128JV", "its schematic, sheet 2: U2 W25Q128JVPIQ"),
            ("sparkfun-iot-redboard-rp2350", "W25Q128JV", "its schematic, core sheet: U3 W25Q128JVPIM"),
        ];
        let takes_the_block_erase =
            |part: &str| TAKES_THE_BLOCK_ERASE.iter().any(|takes| part.starts_with(takes));

        let mut checked = 0;
        for row in PROGRAMMING {
            let block_erase = match (row.programmer, row.alternate) {
                (Programmer::Rp2350Probe { block_erase, .. }, _)
                | (_, Some(Programmer::Rp2350Probe { block_erase, .. })) => block_erase,
                _ => continue,
            };
            let board = catalog::load_board(row.board)
                .unwrap_or_else(|| panic!("{}: a catalog board", row.board));
            let in_facts = board
                .memory
                .iter()
                .find(|region| region.kind == "flash")
                .map(|region| region.part.clone())
                .filter(|part| !part.is_empty());
            let by_document = NAMED_BY_A_DOCUMENT.iter().find(|(id, ..)| *id == row.board);
            if let Some((_, part, document)) = by_document {
                assert!(
                    in_facts.is_none(),
                    "{}: its facts now name its flash part, so drop the entry for {document}",
                    row.board
                );
                assert!(takes_the_block_erase(part), "{}: {part}", row.board);
            }
            let part = in_facts.as_deref().or(by_document.map(|(_, part, _)| *part));
            assert_eq!(
                block_erase,
                part.is_some_and(takes_the_block_erase),
                "{}: block_erase against the flash part {part:?} its documents name",
                row.board
            );
            checked += 1;
        }
        assert_eq!(checked, 11, "every RP2350 row, and only those, has a probe route to check");
    }

    /// An image that carries no PICOBIN block is refused for each of these boards on both routes,
    /// as for a Pico 2: the guard asks the chip the image boots on, whatever the board's
    /// ahead-of-time target.
    #[test]
    fn an_unstamped_image_is_refused_for_each_pico_lipo_2_and_feather_rp2350() {
        let plain = linked_elf(&[(RP2_XIP_BASE, &[0u8; 700])]);
        let unstamped = image_file("lipo-feather-stamp", "plain.elf", &plain);
        for board in LIPO_2_AND_FEATHER_RP2350_BOARDS {
            let row = programmer_for(board).unwrap_or_else(|refusal| panic!("{board}: {refusal}"));
            for via in [None, Some("probe")] {
                let route = route_for(row, via).expect("a route");
                let error = prepare_image(&unstamped, row, route, &placed(row, route))
                    .expect_err("an unstamped RP2350 image");
                assert!(
                    error.contains("PICOBIN"),
                    "{board} {via:?}: it names what is missing: {error}"
                );
            }
        }
    }

    /// Each of the four boards bounds an image by its own flash: 16 MB on the two Pimoroni boards
    /// and 8 MB on the two Feathers. An ELF that runs past the Pico 2's 4 MB fits each of them, and
    /// one that runs past a board's own flash is refused on both routes, naming what the board
    /// holds.
    #[test]
    fn each_pico_lipo_2_and_feather_rp2350_image_is_bounded_by_its_own_flash() {
        let code = stamped(700);
        let data = [0xAA_u8; 16];
        let past_4mb = linked_elf(&[(RP2_XIP_BASE, &code), (RP2_XIP_BASE + 0x40_0000, &data)]);
        let fits = image_file("lipo-feather-fit", "fits.elf", &past_4mb);
        let flashes = [0x100_0000_u32, 0x100_0000, 0x80_0000, 0x80_0000];
        for (board, flash) in LIPO_2_AND_FEATHER_RP2350_BOARDS.into_iter().zip(flashes) {
            let past_flash = linked_elf(&[(RP2_XIP_BASE, &code), (RP2_XIP_BASE + flash, &data)]);
            let over = image_file("lipo-feather-fit", &format!("over-{board}.elf"), &past_flash);
            let row = programmer_for(board).unwrap_or_else(|refusal| panic!("{board}: {refusal}"));
            for via in [None, Some("probe")] {
                let route = route_for(row, via).expect("a route");
                prepare_image(&fits, row, route, &placed(row, route))
                    .unwrap_or_else(|why| panic!("{board} {via:?}: past 4 MB fits {flash} B: {why}"));
                let error = prepare_image(&over, row, route, &placed(row, route))
                    .expect_err("larger than the flash");
                let end = format!("{:#010x}", RP2_XIP_BASE + flash + 0x10);
                assert!(error.contains(&end), "{board} {via:?}: where it ends, {end}: {error}");
                assert!(
                    error.contains(&format!("{flash} B of flash")),
                    "{board} {via:?}: what the board holds: {error}"
                );
                let over = if board.ends_with("-w") { 16 + 0x2000 } else { 16 };
                assert!(error.contains(&format!("-- {over} B too many")), "{board} {via:?}: by how much: {error}");
            }
        }
    }

    /// **BOTH OF THE ESP32-C6 DevKitC-1's ROUTES GO THROUGH THE USB CONNECTOR THAT REACHES THE CHIP's
    /// OWN USB-SERIAL-JTAG CONTROLLER**, so neither needs hardware the owner lacks, and its default is
    /// the one that reads every byte back: the chip's own JTAG. `--via serial-port` takes the chip's
    /// ROM over the same controller's serial port, `--via probe` takes the default, which is already
    /// the probe route, and `--via volume` is refused, because the board has no drive. A controller
    /// named with `--probe` takes the JTAG route, and with `--via serial-port` the ROM's. The word
    /// `serial` alone names no route: it would name a serial port and a USB serial number alike.
    #[test]
    fn the_esp32_c6_is_written_over_its_own_jtag_and_by_its_rom_with_via_serial_port() {
        let c6 = programmer_for("espressif-esp32-c6-devkitc-1").expect("the ESP32-C6 DevKitC-1 is routed");
        let chip = &lamella_esp_chip::ESP32_C6;
        let jtag = Programmer::EspUsbJtag { chip, flash: C6_DEVKITC_1_FLASH };
        let serial = Programmer::EspRomSerial { chip, flash: C6_DEVKITC_1_FLASH };
        assert_eq!((c6.programmer, c6.alternate, c6.aot_target), (jtag, Some(serial), None));
        assert_eq!(route_for(c6, None), Ok(jtag), "the default");
        assert_eq!(route_for(c6, Some("probe")), Ok(jtag), "the default is the probe route");
        assert_eq!(route_for(c6, Some("serial-port")), Ok(serial));
        assert_eq!(route_for(c6, Some(" serial-port ")), Ok(serial), "trimmed, as every value is");
        let bare = route_for(c6, Some("serial")).expect_err("the word alone is no route");
        assert!(bare.starts_with("--via takes `probe`, `volume` or `serial-port`, not `serial`."), "{bare}");
        assert_eq!(
            route_for(c6, Some("volume")),
            Err(String::from(
                "espressif-esp32-c6-devkitc-1 has no bootloader drive, so --via volume cannot be honored.\n\n\
                 It is written by the chip's own JTAG, over its USB-Serial-JTAG controller, and with --via \
                 serial-port by the chip's ROM, over the serial port of its USB-Serial-JTAG controller."
            ))
        );
        let mac = Some("9C:CC:01:43:DD:C8");
        let ask = |via, probe| route_for_request(c6, via, probe, None, None);
        assert_eq!(ask(None, mac), Ok(jtag), "the controller named: its JTAG");
        assert_eq!(ask(Some("serial-port"), mac), Ok(serial), "and with --via serial-port, its ROM");
        assert_eq!(ask(Some("probe"), mac), Ok(jtag));
        let error = ask(Some("volume"), mac).expect_err("--probe with --via volume");
        assert!(error.contains("which espressif-esp32-c6-devkitc-1 does not have"), "{error}");
    }

    /// **`--via serial-port` IS REFUSED BY NAME ON A BOARD THAT HAS NO ROUTE THROUGH A SERIAL PORT**,
    /// rather than taken as its own route: a bootloader drive, a system bootloader and a debugger are
    /// not a chip ROM's serial port.
    #[test]
    fn a_serial_route_that_does_not_exist_is_refused_rather_than_ignored() {
        let mut refused = 0;
        for row in PROGRAMMING {
            let serial = std::iter::once(row.programmer)
                .chain(row.alternate)
                .any(|route| matches!(route, Programmer::EspRomSerial { .. }));
            if serial {
                continue;
            }
            let error = route_for(row, Some("serial-port")).expect_err("no route through a serial port on this board");
            let opening =
                format!("{} has no route through a serial port in this build, so --via serial-port cannot be honored.", row.board);
            assert!(error.starts_with(&opening), "{error}");
            assert!(error.contains(row.programmer.description()), "and says how it is written: {error}");
            refused += 1;
        }
        assert!(refused > 0, "no board without a route through a serial port was asked");
    }

    /// **AN ESPRESSIF ROUTE CARRIES ITS BOARD's FLASH, AND THE BOARD's FACTS STATE ITS SIZE TOO**: the
    /// serial route tells the ROM the size, the JTAG route bounds an image by it, and an image's header
    /// asks the ROM for the flash's mode and clock, while every other check reads the board's
    /// `[[memory]]` flash region. So the size is held equal to that region, and the clock to one the
    /// chip's row gives a header code for.
    #[test]
    fn an_espressif_routes_flash_is_its_boards_flash_region_at_a_clock_its_chip_lists() {
        let mut checked = 0;
        for row in PROGRAMMING {
            for route in std::iter::once(row.programmer).chain(row.alternate) {
                let (Programmer::EspRomSerial { chip, flash } | Programmer::EspUsbJtag { chip, flash }) = route else {
                    continue;
                };
                let (table, _) = catalog::resolve(row.board).expect("every routed board resolves");
                assert_eq!(i64::from(flash.size.bytes()), table.xip_flash(), "{}: {route:?}", row.board);
                let boot = chip.boot.expect("the row of every chip a board names says how its ROM boots");
                assert!(
                    boot.flash_frequencies.iter().any(|clock| clock.mhz == flash.frequency_mhz),
                    "{}: {route:?}: the {}'s row gives no header code for {} MHz",
                    row.board,
                    chip.name,
                    flash.frequency_mhz
                );
                checked += 1;
            }
        }
        assert!(checked >= 6, "only {checked} Espressif routes were checked");
    }

    /// **BOTH ESP32-P4 BOARDS ARE WRITTEN THROUGH THE CHIP's ROM, AND BY NOTHING ELSE**: the flash's pins on this chip are
    /// not GPIOs, so its own JTAG does not reach the flash. A controller named with `--probe` is taken on that
    /// route, `--via serial-port` names it, and `--via probe` and `--via volume` are refused, saying which route the
    /// board has.
    #[test]
    fn both_esp32_p4_boards_are_written_through_the_chips_rom_alone() {
        for board in ["espressif-esp32-p4x-function-ev-board", "m5stack-corep4x"] {
            let row = programmer_for(board).expect("the board is routed");
            let Programmer::EspRomSerial { chip, .. } = row.programmer else {
                panic!("{board}: {:?}", row.programmer);
            };
            assert_eq!((chip.name, row.alternate, row.programmer.flash_base()), ("ESP32-P4", None, Ok(0x2000)), "{board}");
            assert!(crate::esp::jtag_route_facts(chip).is_err(), "{board}: no fact gives JTAG a way to this flash");
            let ask = |via, probe| route_for_request(row, via, probe, None, None);
            let controller = Some("E8:F6:0A:00:00:01");
            for via in [None, Some("serial-port")] {
                assert_eq!(ask(via, None), Ok(row.programmer), "{board} {via:?}");
                assert_eq!(ask(via, controller), Ok(row.programmer), "{board} {via:?}: the controller named");
            }
            for via in ["probe", "volume"] {
                let why = ask(Some(via), None).expect_err("the board has one route");
                assert!(why.contains(board) && why.contains("the chip's ROM"), "{board} {via}: {why}");
            }
            let why = ask(Some("volume"), controller).expect_err("the board has no drive");
            assert!(why.contains(board) && why.contains("the chip's own USB-Serial-JTAG controller"), "{board}: {why}");
            for (volume, device) in [(Some("D:"), None), (None, Some("SERIAL01"))] {
                let why = route_for_request(row, None, controller, volume, device).expect_err("it has neither");
                assert!(why.contains(board) && !why.contains("a debug probe"), "{board}: {why}");
            }
        }
    }

    /// **THE ESP32-S31-Function-CoreBoard-1 IS WRITTEN OVER ITS CHIP's OWN JTAG, OR THROUGH ITS ROM
    /// OVER ITS SERIAL PORT**, with the board's flash as the headers of its factory image give it:
    /// 16 MB, in DIO at 80 MHz. The JTAG route is its default and the route through the ROM its
    /// alternate, as on the ESP32-C6-DevKitC-1, and both place an image at flash offset `0x2000`, where
    /// the chip's ROM boots one. `--via serial-port` chooses the alternate.
    #[test]
    fn the_s31_coreboard_is_written_over_its_own_jtag_or_through_its_rom_over_its_serial_port() {
        let s31 = programmer_for("espressif-esp32-s31-function-coreboard-1").expect("the S31 CoreBoard is routed");
        let flash = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb16, frequency_mhz: 80 };
        let jtag = Programmer::EspUsbJtag { chip: &lamella_esp_chip::ESP32_S31, flash };
        let serial = Programmer::EspRomSerial { chip: &lamella_esp_chip::ESP32_S31, flash };
        assert_eq!((s31.programmer, s31.alternate, s31.aot_target), (jtag, Some(serial), None));
        assert_eq!(route_for(s31, None), Ok(jtag), "the default");
        assert_eq!(route_for(s31, Some("probe")), Ok(jtag), "the default is the probe route");
        assert_eq!(route_for(s31, Some("serial-port")), Ok(serial), "the alternate");
        let mac = Some("1C:29:04:D0:C4:58");
        let ask = |via, probe| route_for_request(s31, via, probe, None, None);
        assert_eq!(ask(None, mac), Ok(jtag), "the controller named: its JTAG");
        assert_eq!(ask(Some("serial-port"), mac), Ok(serial), "and with --via serial-port, its ROM");
        assert_eq!(jtag.flash_base(), Ok(0x2000));
        assert_eq!(serial.flash_base(), Ok(0x2000));
    }

    /// **ON AN ESPRESSIF ROUTE THE WRITE GOES OVER THE CHIP's OWN USB-SERIAL-JTAG CONTROLLER**, which
    /// presents neither a bootloader drive nor a DFU bootloader, so `--volume` and `--dfu` are refused
    /// saying so, on both routes. The controller is named with `--probe`, by its USB serial number,
    /// which is the chip's MAC address.
    #[test]
    fn on_an_espressif_route_a_drive_or_a_bootloader_is_refused_naming_the_controller() {
        let chip = &lamella_esp_chip::ESP32_C6;
        let mac = "9C:CC:01:43:DD:C8";
        for route in [
            Programmer::EspUsbJtag { chip, flash: C6_DEVKITC_1_FLASH },
            Programmer::EspRomSerial { chip, flash: C6_DEVKITC_1_FLASH },
        ] {
            assert_eq!(
                selector_for(route, None, Some("D:"), None),
                Err(String::from(
                    "--volume names a bootloader drive, and this write goes over the chip's own \
                     USB-Serial-JTAG controller, which presents none.\n\n\
                     Leave out --volume. Name the controller with --probe <serial-number> when several are \
                     attached: its USB serial number is the chip's MAC address."
                )),
                "{route:?}"
            );
            assert_eq!(
                selector_for(route, None, None, Some("SERIAL01")),
                Err(String::from(
                    "--dfu names a system bootloader over USB DFU, and this write goes over the chip's \
                     own USB-Serial-JTAG controller, which presents none.\n\n\
                     Leave out --dfu. Name the controller with --probe <serial-number> when several are \
                     attached: its USB serial number is the chip's MAC address."
                )),
                "{route:?}"
            );
            assert_eq!(selector_for(route, Some(mac), None, None), Ok(Some(mac.to_owned())), "{route:?}");
            assert_eq!(
                selector_for(route, Some(" "), None, None),
                Err(String::from(
                    "--probe was given no serial number. The chip's USB-Serial-JTAG controller is named \
                     by its USB serial number, which is the chip's MAC address."
                )),
                "{route:?}"
            );
        }
    }

    #[test]
    fn an_unknown_route_explains_the_three_that_exist() {
        let row = PROGRAMMING
            .iter()
            .find(|r| r.board == "raspberrypi-pico-2")
            .expect("listed");
        let error = route_for(row, Some("swd")).expect_err("not a route");
        assert!(
            error.starts_with("--via takes `probe`, `volume` or `serial-port`, not `swd`."),
            "all three named: {error}"
        );
        assert!(
            error.contains("CANNOT read the flash back"),
            "and the difference that matters is stated, unmangled: {error}"
        );
        assert!(
            error.contains("\n  serial-port  write through the chip's ROM"),
            "the serial-port route, in the column the other two are in: {error}"
        );
        assert!(
            error.contains("\n  volume       copy the image") && error.contains("\n  probe        write over a debug probe"),
            "the other two, in the column the longest name sets: {error}"
        );
    }

    #[test]
    fn the_required_artifact_follows_the_route_not_the_board() {
        let row = PROGRAMMING
            .iter()
            .find(|r| r.board == "raspberrypi-pico-2")
            .expect("listed");
        let volume = route_for(row, Some("volume")).expect("volume route");
        let probe = route_for(row, Some("probe")).expect("probe route");
        assert!(
            matches!(
                volume.required_format(),
                Some(crate::artifact::Format::Uf2 { .. })
            ),
            "a bootloader volume takes a UF2"
        );
        assert_eq!(probe.required_format(), None, "a probe takes raw bytes");
        assert_eq!(
            volume.flash_base(),
            probe.flash_base(),
            "the same chip, the same address"
        );
    }

    #[test]
    fn a_uf2_is_recognized_so_it_is_never_wrapped_a_second_time() {
        let flat = [0xAAu8; 32];
        assert!(!is_uf2(&flat), "a flat image is not a UF2");
        let wrapped = crate::artifact::Format::Uf2 {
            family: RP2350_UF2_FAMILY,
        }
        .render(&flat, RP2_XIP_BASE);
        assert!(
            is_uf2(&wrapped),
            "and the wrapper produces one this recognizes"
        );
        assert!(
            !is_uf2(&[]),
            "an empty image is not a UF2 and must not panic"
        );
        assert!(
            !is_uf2(&[0x55, 0x46]),
            "nor is anything shorter than the magic"
        );
    }

    #[test]
    fn the_volume_mechanism_declares_that_it_cannot_read_back() {
        use lamella_flash_backend::FlashBackend as _;
        let mut backend = crate::backends::Uf2Volume::new(None, RP2_XIP_BASE, RP2350_UF2_FAMILY);
        let image = lamella_flash_backend::Image {
            bytes: &[0u8; 4],
            base: RP2_XIP_BASE,
        };
        assert!(
            backend.read_back(&image).is_none(),
            "a bootloader volume unmounts; there is no path back to the programmed bytes"
        );
    }

    #[test]
    fn an_unstamped_rp2350_image_is_refused_by_name() {
        let plain = vec![0u8; 512];
        let error = check_rp2350_stamp(&plain, Some("rp2350")).expect_err("no PICOBIN block");
        assert!(
            error.contains("PICOBIN"),
            "it names what is missing: {error}"
        );
        assert!(
            error.contains("no symptom"),
            "and why nothing will report it: {error}"
        );
    }

    #[test]
    fn a_stamped_rp2350_image_passes_wherever_the_block_sits() {
        for offset in [0x40usize, 0x800] {
            let mut image = vec![0u8; PICOBIN_SCAN_BYTES];
            image[offset..offset + 4].copy_from_slice(&PICOBIN_BLOCK_START.to_le_bytes());
            assert!(
                check_rp2350_stamp(&image, Some("rp2350")).is_ok(),
                "a block at {offset:#x} is within the window the bootrom scans"
            );
        }
    }

    #[test]
    fn the_stamp_guard_does_not_fire_on_other_parts() {
        let plain = vec![0u8; 512];
        for chip in ["nrf51", "nrf52833", "rp2040", "stm32u5a5"] {
            assert!(
                check_rp2350_stamp(&plain, Some(chip)).is_ok(),
                "{chip} has no PICOBIN block and does not need one"
            );
        }
    }

    #[test]
    fn the_stamp_guard_does_not_fire_on_a_board_that_names_no_chip() {
        let plain = vec![0u8; 512];
        assert!(
            check_rp2350_stamp(&plain, None).is_ok(),
            "a board whose facts name no chip is not an RP2350"
        );
    }

    /// The guard asks the board's chip, so every RP2350 row's board answers `rp2350`, whether or
    /// not this build compiles for it, and no other row's board does.
    #[test]
    fn the_stamp_guard_reads_the_chip_of_every_rp2350_row() {
        for row in PROGRAMMING {
            let chip = catalog::load_board(row.board).map(|board| board.family);
            let rp2350_route = matches!(
                row.programmer,
                Programmer::Uf2Volume { family: RP2350_UF2_FAMILY, .. }
                    | Programmer::Rp2350Probe { .. }
            );
            assert_eq!(
                chip.as_deref() == Some("rp2350"),
                rp2350_route,
                "{}: {chip:?}",
                row.board
            );
        }
    }

    #[test]
    fn a_short_image_is_scanned_rather_than_panicking() {
        let stub = vec![0u8; 22];
        assert!(
            check_rp2350_stamp(&stub, Some("rp2350")).is_err(),
            "short and unstamped is still unstamped"
        );
    }

    #[test]
    fn the_image_our_own_builder_emits_passes_the_guard() {
        let image = lamella_aot::build::rp2350_boot_image(0, &[0x00, 0xBF, 0x00, 0xBF]);
        assert!(
            check_rp2350_stamp(&image, Some("rp2350")).is_ok(),
            "our own RP2350 boot image must carry the block this guard looks for"
        );
        assert!(
            image.len() < PICOBIN_SCAN_BYTES,
            "and it is shorter than the scanned window"
        );
    }

    #[test]
    fn every_programmable_board_resolves_and_names_a_target_the_backend_knows() {
        for row in PROGRAMMING {
            assert!(
                catalog::load_board(row.board).is_some(),
                "{}: not a board in the catalog -- `lamella boards` does not list it",
                row.board
            );
            if let Some(target) = row.aot_target {
                assert!(
                    lamella_aot::build::CORTEX_M_TARGETS.contains(&target) || lamella_aot::build::links(target),
                    "{}: the backend does not know a chip called {:?}; its flat tier knows {:?}, and its \
                     linked tier has no plan for it either",
                    row.board,
                    target,
                    lamella_aot::build::CORTEX_M_TARGETS
                );
            }
        }
        assert!(
            !PROGRAMMING.is_empty(),
            "an empty table would pass every assertion above"
        );
    }

    #[test]
    fn every_route_agrees_with_the_debugger_its_board_carries() {
        let mut checked = 0;
        for row in PROGRAMMING {
            let board = catalog::load_board(row.board)
                .expect("the census above already requires every board to resolve");
            let onboard = board.debug.as_ref().map(|debug| debug.onboard.as_str());
            let wants = match row.programmer {
                Programmer::StlinkOnboard { .. } => "st-link",
                Programmer::EdbgOnboard { .. } => "edbg",
                Programmer::MicrobitV1Daplink | Programmer::MicrobitV2Daplink => "cmsis-dap",
                Programmer::Rp2350Probe { .. }
                | Programmer::Rp2040Probe { .. }
                | Programmer::SamExternalProbe { .. }
                | Programmer::StExternalProbe { .. } => "none",
                Programmer::StDfu { .. } => "none",
                Programmer::Uf2Volume { .. } => continue,
                Programmer::EspRomSerial { .. } | Programmer::EspUsbJtag { .. } => "chip-usb-jtag",
            };
            assert_eq!(
                onboard,
                Some(wants),
                "{}: its default route needs an on-board debugger of kind {wants:?}, and the board's \
                 `[debug] onboard` is {onboard:?}",
                row.board
            );
            checked += 1;
        }
        assert!(checked > 0, "no row was checked, so this proved nothing");
    }

    #[test]
    fn a_uf2_board_names_its_chip_family_and_a_probe_board_names_none() {
        assert_eq!(uf2_family_for_board("raspberrypi-pico-2"), Some(RP2350_UF2_FAMILY));
        assert_eq!(uf2_family_for_board("raspberrypi-pico-2-w"), Some(RP2350_UF2_FAMILY));
        assert_eq!(uf2_family_for_board("raspberrypi-pico"), Some(RP2040_UF2_FAMILY));
        assert_ne!(
            RP2350_UF2_FAMILY, RP2040_UF2_FAMILY,
            "the two generations must not share a family, or each would accept the other's image"
        );
        assert_eq!(
            uf2_family_for_board("bbc-micro-bit-v2"),
            None,
            "written over a probe, not a volume"
        );
    }

    #[test]
    fn no_board_appears_twice() {
        let mut seen: Vec<&str> = PROGRAMMING.iter().map(|row| row.board).collect();
        seen.sort_unstable();
        let count = seen.len();
        seen.dedup();
        assert_eq!(seen.len(), count, "a board is listed twice: {seen:?}");
    }

    use lamella_probe_core::{CallFrame, ProbeError};

    /// A probe whose reset line is recorded and whose bring-up can be refused, for the attach that
    /// holds reset while it brings the wire up.
    ///
    /// **ONLY THE BRING-UP AND THE LINE ARE MODELLED.** Everything else refuses, because an attach
    /// that is refused while it brings the wire up must not go on to touch the part.
    #[derive(Default)]
    struct ResetLine {
        /// Every level the line was driven to, `true` for asserted, in order.
        driven: Vec<bool>,
        /// Whether bringing the wire up is refused.
        connect_refused: bool,
        /// Whether opening memory access is refused.
        init_mem_refused: bool,
    }

    impl ResetLine {
        /// Whether the line is asserted now: the last level it was driven to.
        fn held(&self) -> bool {
            self.driven.last().copied().unwrap_or(false)
        }
    }

    fn refused(step: &str) -> ProbeError {
        ProbeError::Protocol(format!("{step} refused"))
    }

    impl lamella_probe_core::CoreMemory for ResetLine {
        fn read_word(&mut self, _address: u32) -> Result<u32, ProbeError> {
            unreachable!("a refused bring-up reads nothing")
        }
        fn write_word(&mut self, _address: u32, _value: u32) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up writes nothing")
        }
        fn set_reset(&mut self, assert: bool) -> Result<u8, ProbeError> {
            self.driven.push(assert);
            Ok(0)
        }
    }

    impl lamella_probe_core::TargetAccess for ResetLine {
        fn connect(&mut self) -> Result<(), ProbeError> {
            if self.connect_refused { Err(refused("connect")) } else { Ok(()) }
        }
        fn init_mem(&mut self) -> Result<(), ProbeError> {
            if self.init_mem_refused { Err(refused("init_mem")) } else { Ok(()) }
        }
        fn set_reset(&mut self, assert: bool) -> Result<u8, ProbeError> {
            lamella_probe_core::CoreMemory::set_reset(self, assert)
        }
        fn read_idcode(&mut self) -> Result<u32, ProbeError> {
            unreachable!("the attach does not read the debug port's id")
        }
        fn read_word(&mut self, _address: u32) -> Result<u32, ProbeError> {
            unreachable!("a refused bring-up reads nothing")
        }
        fn write_word(&mut self, _address: u32, _value: u32) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up writes nothing")
        }
        fn read_words_into(&mut self, _address: u32, _out: &mut [u32]) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up reads nothing")
        }
        fn write_words(&mut self, _address: u32, _words: &[u32]) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up writes nothing")
        }
        fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
            unreachable!("a refused bring-up reads nothing")
        }
        fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up writes nothing")
        }
        fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
            unreachable!("a refused bring-up reads nothing")
        }
        fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up writes nothing")
        }
        fn halt(&mut self) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up does not halt the core")
        }
        fn resume(&mut self) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up does not run the core")
        }
        fn step(&mut self) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up does not run the core")
        }
        fn is_halted(&mut self) -> Result<bool, ProbeError> {
            unreachable!("a refused bring-up does not ask")
        }
        fn wait_halted(&mut self) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up does not wait")
        }
        fn reset_and_run(&mut self) -> Result<(), ProbeError> {
            unreachable!("the attach drives the line itself")
        }
        fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
            unreachable!("the attach drives the line itself")
        }
        fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
            unreachable!("a refused bring-up reads no register")
        }
        fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
            unreachable!("a refused bring-up writes no register")
        }
        fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
            unreachable!("the catch is armed only once memory answers")
        }
        fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
            unreachable!("the catch is armed only once memory answers")
        }
        fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
            unreachable!("an attach plants no breakpoint")
        }
        fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
            unreachable!("an attach plants no breakpoint")
        }
        fn set_breakpoints(&mut self, _addresses: &[u32]) -> Result<(), ProbeError> {
            unreachable!("an attach plants no breakpoint")
        }
        fn call_target(
            &mut self,
            _address: u32,
            _args: &[u32],
            _frame: &CallFrame,
        ) -> Result<u32, ProbeError> {
            unreachable!("an attach calls nothing on the target")
        }
    }

    /// **A TOOL READING AHEAD OF A WRITE HOLDS A PART IN RESET ONLY WHERE THE WRITE DOES.** The two
    /// cases this exists for: an STM32H7 answers its debug port and refuses memory while it runs,
    /// so its write attaches under reset; a SAM D21 does not answer its debug port while held, so
    /// its write attaches plainly and nothing reading it may hold it.
    #[test]
    fn a_route_holds_the_core_in_reset_exactly_where_its_write_does() {
        let row = |board: &str| {
            PROGRAMMING
                .iter()
                .find(|row| row.board == board)
                .unwrap_or_else(|| panic!("{board} is routed"))
                .programmer
        };
        assert_eq!(
            row("st-nucleo-h755zi-q").under_reset(),
            Some(UnderReset { low_power_debug: None }),
            "an H7's write attaches under reset"
        );
        assert_eq!(row("arduino-zero").under_reset(), None, "a SAM D21's write attaches plainly");
        for row in PROGRAMMING {
            if let Some(held) = row.programmer.under_reset() {
                match row.programmer {
                    Programmer::StlinkOnboard { family, .. } | Programmer::StExternalProbe { family } => {
                        assert!(family.plan().attach_under_reset, "{}", row.board);
                        assert_eq!(held.low_power_debug, family.plan().low_power_debug, "{}", row.board);
                    }
                    other => panic!("{} attaches plainly and reads as held: {other:?}", row.board),
                }
            }
        }
    }

    /// **A REFUSED BRING-UP RELEASES THE LINE IT ASSERTED.** The attach holds reset and then brings
    /// the wire up, and a part whose debug port does not answer while it is held refuses that
    /// bring-up every time. Returning the refusal with the line still asserted leaves the part held
    /// in reset, where it answers nothing and looks dead to whoever touches it next.
    #[test]
    fn an_attach_refused_while_the_wire_comes_up_releases_the_reset_it_asserted() {
        for (step, mut probe) in [
            ("connect", ResetLine { connect_refused: true, ..ResetLine::default() }),
            ("init_mem", ResetLine { init_mem_refused: true, ..ResetLine::default() }),
        ] {
            let refusal = attach_under_reset(&mut probe, None).expect_err("the bring-up is refused");
            assert_eq!(refusal, refused(step), "the refusal is the step's own");
            assert_eq!(
                probe.driven.first(),
                Some(&true),
                "the attach asserts reset before it brings the wire up"
            );
            assert!(
                !probe.held(),
                "a refused {step} left the line asserted: driven {:?}",
                probe.driven
            );
        }
    }

    /// A chip the table names whose row holds none of the groups a route needs: the ESP32-S31's row,
    /// with every group stated empty.
    const NAMED_ONLY: lamella_esp_chip::EspChip =
        lamella_esp_chip::EspChip { flash: None, boot: None, rom_serial: None, ..lamella_esp_chip::ESP32_S31 };

    /// A chip whose row gives what reaches its flash and not where its ROM boots an image from: the
    /// ESP32-S31's row with its flash group alone.
    const FLASH_ONLY: lamella_esp_chip::EspChip =
        lamella_esp_chip::EspChip { boot: None, rom_serial: None, ..lamella_esp_chip::ESP32_S31 };

    /// **AN ESP32-S31 ROUTE PLACES AN IMAGE AT FLASH OFFSET `0x2000`**, where the chip's ROM boots one,
    /// on either route.
    #[test]
    fn an_s31_route_places_an_image_at_0x2000() {
        for route in [
            Programmer::EspUsbJtag { chip: &lamella_esp_chip::ESP32_S31, flash: S31_COREBOARD_1_FLASH },
            Programmer::EspRomSerial { chip: &lamella_esp_chip::ESP32_S31, flash: S31_COREBOARD_1_FLASH },
        ] {
            assert_eq!(route.flash_base(), Ok(0x2000));
        }
    }

    /// **AN ESPRESSIF ROUTE WHOSE CHIP's ROW DOES NOT SAY WHERE ITS ROM BOOTS AN IMAGE FROM HAS NO
    /// FLASH BASE**: asked where an image goes, either route to the ESP32-S31 refuses in a reader's
    /// words, which every verb that asks passes on.
    #[test]
    fn an_espressif_route_whose_chip_does_not_say_where_its_rom_boots_has_no_flash_base() {
        assert_eq!(NAMED_ONLY.boot, None);
        for route in [
            Programmer::EspUsbJtag { chip: &NAMED_ONLY, flash: S31_COREBOARD_1_FLASH },
            Programmer::EspRomSerial { chip: &NAMED_ONLY, flash: S31_COREBOARD_1_FLASH },
        ] {
            assert_eq!(route.flash_base(), Err(String::from("the chip table does not say where the ESP32-S31's ROM boots an image from, so lamella cannot place an image for it")));
        }
    }

    /// **EACH ESPRESSIF ROUTE REFUSES A CHIP WHOSE ROW LACKS WHAT IT NEEDS BEFORE IT OPENS ANYTHING**,
    /// naming every fact the table does not give. The write names a serial number no device carries,
    /// so a route that went on to open its port or its controller would be refused in other words.
    #[test]
    fn each_espressif_route_refuses_a_chip_whose_row_lacks_what_it_needs_before_it_opens_anything() {
        let placement = placement::Placement::Start { base: 0 };
        let nobody = Some("00:00:00:00:00:00");
        let jtag = Programmer::EspUsbJtag { chip: &NAMED_ONLY, flash: S31_COREBOARD_1_FLASH };
        assert_eq!(
            write(jtag, &placement, &[0; 4], nobody, &mut |_| {}).map(|_| ()),
            Err(String::from(
                "the chip table does not say where the ESP32-S31's ROM boots an image from, and gives the ESP32-S31 no flash pins or routine RAM, so lamella flash cannot write it over JTAG\n\nNothing was written."
            ))
        );
        let flash_only = Programmer::EspUsbJtag { chip: &FLASH_ONLY, flash: S31_COREBOARD_1_FLASH };
        assert_eq!(
            write(flash_only, &placement, &[0; 4], nobody, &mut |_| {}).map(|_| ()),
            Err(String::from(
                "the chip table does not say where the ESP32-S31's ROM boots an image from, so lamella flash cannot write it over JTAG\n\nNothing was written."
            ))
        );
        let serial = Programmer::EspRomSerial { chip: &NAMED_ONLY, flash: S31_COREBOARD_1_FLASH };
        assert_eq!(
            write(serial, &placement, &[0; 4], nobody, &mut |_| {}).map(|_| ()),
            Err(String::from(
                "the chip table does not say where the ESP32-S31's ROM boots an image from or how it speaks the serial download protocol, so lamella flash cannot write it through its ROM\n\nNothing was written."
            ))
        );
    }

    /// **AN ESPRESSIF CHIP's OWN JTAG WRITES NO FLASH REGION, AND IS REFUSED BEFORE IT IS ASKED WHERE AN IMAGE GOES**:
    /// a route whose chip's row lacks the boot facts gets the regions' refusal, which names the routes that do write
    /// one, and no file is read.
    #[test]
    fn regions_refuse_a_jtag_route_before_it_is_asked_where_an_image_goes() {
        let row = programmer_for("espressif-esp32-c6-devkitc-1").expect("the C6 is routed");
        let route = Programmer::EspUsbJtag { chip: &NAMED_ONLY, flash: S31_COREBOARD_1_FLASH };
        let missing = [std::path::PathBuf::from("no-such-region-file.bin")];
        let why = prepare_regions(&missing, row, route, &placement::Placement::Start { base: 0 }, None).unwrap_err();
        assert!(
            why.starts_with(
                "a flash region is written only through an RP2350's probe or its BOOTSEL drive, or through an Espressif \
                 chip's ROM, and this write to espressif-esp32-c6-devkitc-1 goes through the chip's own JTAG"
            ),
            "{why}"
        );
    }

    /// **EVERY ROUTE A BOARD ROW NAMES IS WHOLE**: each Espressif route finds every fact it needs in
    /// its chip's row of the chip table, so no board names a chip its routes would refuse; and each
    /// route wraps a flat image as a UF2 exactly when the format it requires is a UF2.
    #[test]
    fn every_route_a_board_row_names_is_whole() {
        let flat = [0x13, 0, 0, 0];
        for row in PROGRAMMING {
            for route in std::iter::once(row.programmer).chain(row.alternate) {
                match route {
                    Programmer::EspRomSerial { chip, .. } => {
                        let facts = crate::esp::serial_route_facts(chip);
                        assert!(facts.is_ok(), "{}: {route:?}: {facts:?}", row.board);
                    }
                    Programmer::EspUsbJtag { chip, .. } => {
                        let facts = crate::esp::jtag_route_facts(chip);
                        assert!(facts.is_ok(), "{}: {route:?}: {facts:?}", row.board);
                    }
                    _ => {}
                }
                let takes_uf2 = matches!(route.required_format(), Some(crate::artifact::Format::Uf2 { .. }));
                assert_eq!(wrap_for_route(route, &flat).is_some(), takes_uf2, "{}: {route:?}", row.board);
            }
        }
    }
}
