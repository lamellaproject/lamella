//! The Espressif routes: an Espressif chip's flash written through the chip's own ROM, over the
//! serial port its USB-Serial-JTAG controller presents, and the port found by the chip's MAC address;
//! or over the chip's own JTAG, through the same controller's JTAG interface.
//!
//! A chip with a USB-Serial-JTAG controller is reached through the board's USB connector with no
//! probe: the controller's USB serial number is the chip's MAC address, which names that one chip.
//! Its serial port reaches the ROM's download mode, and its JTAG interface the chip's RISC-V Debug
//! Module, which runs routines from the chip's RAM that drive the SPI flash beside it.

use std::time::Duration;

/// The chips these routes write, and the address that names one, as the chip table states them.
pub use lamella_esp_chip::{EspChip, Mac, ESP32_C6};
/// A board's flash, as an Espressif route carries it: its size, and the mode and clock an image's
/// header asks the chip's ROM for.
pub use lamella_esp_image::{FlashSettings, FlashSize, SpiMode};
use lamella_esp_chip::{Boot, JtagFlash, RomSerial, ESPRESSIF_VID, USB_SERIAL_JTAG_PID};
use lamella_esp_serial::session::Dialect;
use lamella_esp_serial::{deflate, Command, Connector, FlashParams, Session};
use lamella_esp_serial_host::{drive, drive_timed, Outcome, Port, PortError};
use lamella_esp_usb_jtag::flash::{SpiFlash, SECTOR_SIZE};
use lamella_esp_usb_jtag::usb::UsbTarget;
use lamella_flash_backend::{FlashBackend, FlashError, Image, PartIdentity};
use lamella_probe_core::selection::{choose, Candidate, Selection, Selector};
use lamella_probe_core::TargetAccess;
use lamella_riscv_debug::{reg, Dmi};
use lamella_serial_port::PortInfo;

/// What the route over the chip's own JTAG needs of `chip`'s row of the chip table: where its ROM
/// boots an image from, and what reaches its flash.
///
/// # Errors
/// A chip whose row lacks either, refused naming every fact it lacks, for a reader.
pub fn jtag_route_facts(chip: &EspChip) -> Result<(Boot, JtagFlash), String> {
    let name = chip.name;
    match (chip.boot, chip.flash) {
        (Some(boot), Some(flash)) => Ok((boot, flash)),
        (None, None) => Err(format!(
            "the chip table does not say where the {name}'s ROM boots an image from, and gives the {name} no flash \
             pins or routine RAM, so lamella flash cannot write it over JTAG"
        )),
        (None, Some(_)) => Err(format!(
            "the chip table does not say where the {name}'s ROM boots an image from, so lamella flash cannot write it \
             over JTAG"
        )),
        (Some(_), None) => Err(format!(
            "the chip table gives the {name} no flash pins or routine RAM, so lamella flash cannot write it over JTAG"
        )),
    }
}

/// What the route through the chip's own ROM needs of `chip`'s row of the chip table: where its ROM
/// boots an image from, and how it speaks the serial download protocol.
///
/// # Errors
/// A chip whose row lacks either, refused naming every fact it lacks, for a reader.
pub fn serial_route_facts(chip: &EspChip) -> Result<(Boot, RomSerial), String> {
    let name = chip.name;
    match (chip.boot, chip.rom_serial) {
        (Some(boot), Some(rom_serial)) => Ok((boot, rom_serial)),
        (None, None) => Err(format!(
            "the chip table does not say where the {name}'s ROM boots an image from or how it speaks the serial \
             download protocol, so lamella flash cannot write it through its ROM"
        )),
        (None, Some(_)) => Err(format!(
            "the chip table does not say where the {name}'s ROM boots an image from, so lamella flash cannot write it \
             through its ROM"
        )),
        (Some(_), None) => Err(format!(
            "the chip table does not say how the {name}'s ROM speaks the serial download protocol, so lamella flash \
             cannot write it through its ROM"
        )),
    }
}

/// What a chip's MAC address settles.
const MAC_SETTLES: &str = "the chip's MAC address, which its ROM read from its eFuses: it names this one chip";

/// The line rate the port is opened at. The ROM's download mode over a USB serial port is not paced
/// by it, and a bridge to the chip's UART runs at the ROM's own rate.
pub const ROM_BAUD: u32 = 115_200;

/// An Espressif chip's flash, written by the chip's ROM over a serial port.
///
/// The ROM erases the sectors a write declares, inflates the compressed image as it writes it, and
/// answers the MD5 of the flash it wrote, which the write compares with the image's before it
/// reports success. **The ROM cannot return the flash's bytes, so this route reads nothing back**:
/// [`read_back`](FlashBackend::read_back) answers `None`, and the ROM's digest is what the write gets
/// instead.
///
/// [`identify`](FlashBackend::identify) asks the ROM for the chip's MAC address and its revision before
/// anything is erased. It refuses a chip other than the one named: the port was chosen by its USB serial
/// number, and the chip behind it must read the same address from its eFuses. It also refuses a chip of
/// a revision that the chip table does not describe, which an image made for the chip may not start on.
pub struct EspRomSerial<P: Port> {
    port: P,
    chip: &'static EspChip,
    boot: Boot,
    rom_serial: RomSerial,
    connector: Connector,
    flash: FlashParams,
    named: Option<Mac>,
    /// Why the port failed during the reset that closes a write the ROM verified: [`finish`]
    /// reports it.
    ///
    /// [`finish`]: FlashBackend::finish
    reset_failed: Option<PortError>,
    /// How long the ROM took to answer the write's declaration, once a write has declared.
    declaration_answered_in: Option<Duration>,
}

impl<P: Port> EspRomSerial<P> {
    /// A route to `chip`'s ROM through `port`, reached over `connector`, with `flash` describing the
    /// board's flash; `boot` and `rom_serial` are the chip's facts [`serial_route_facts`] gives, and
    /// `named` is the MAC address the port was chosen by, which the chip must read.
    pub fn new(
        port: P,
        chip: &'static EspChip,
        (boot, rom_serial): (Boot, RomSerial),
        connector: Connector,
        flash: FlashParams,
        named: Option<Mac>,
    ) -> Self {
        EspRomSerial { port, chip, boot, rom_serial, connector, flash, named, reset_failed: None, declaration_answered_in: None }
    }

    /// Gives the port back.
    pub fn into_port(self) -> P {
        self.port
    }

    /// How long the ROM took to answer the last write's declaration; `None` before a write has
    /// declared.
    #[must_use]
    pub fn declaration_answered_in(&self) -> Option<Duration> {
        self.declaration_answered_in
    }

    /// The refusal for a session that ended in `outcome` while `doing`, saying nothing was erased
    /// where nothing could have been.
    fn stopped(&self, outcome: Outcome, doing: &str, erased: bool) -> FlashError {
        let port = self.port.describe();
        let why = match outcome {
            Outcome::Refused(error) => format!("{doing} on {port}: {error}"),
            Outcome::Transport(problem) => format!("{doing}: the serial port {port} failed: {problem}"),
            Outcome::Verified { .. } | Outcome::Identified { .. } => {
                format!("{doing} on {port}: the ROM's session ended in the answer to another question")
            }
        };
        FlashError::Refused(if erased { why } else { format!("{why}\n\nNothing was erased.") })
    }
}

impl<P: Port> FlashBackend for EspRomSerial<P> {
    fn mechanism(&self) -> &'static str {
        match self.connector {
            Connector::ChipUsbSerial => "the chip's ROM, over the serial port of its USB-Serial-JTAG controller",
            Connector::UartBridge => "the chip's ROM, over the board's USB-to-UART bridge",
        }
    }

    /// The flash offset the chip's ROM boots from, which is where an image for it is written.
    fn flash_base(&self) -> u32 {
        self.boot.flash_offset
    }

    /// The chip's MAC address, which the ROM reads from its eFuses, refused unless it is the one the
    /// port was chosen by, and unless the chip is of a revision its row describes. Nothing is attached,
    /// erased or written, and the chip stays in download mode.
    fn identify(&mut self) -> Result<PartIdentity, FlashError> {
        let mut session = Session::identify(self.connector, self.chip, Dialect::from_row(self.rom_serial));
        let (mac, revision) = match drive(&mut session, &mut self.port, &mut |_| {}) {
            Outcome::Identified { mac, revision } => (Mac(mac), revision),
            other => return Err(self.stopped(other, "asking the chip's ROM which chip it is", false)),
        };
        if let Some(named) = self.named
            && named != mac
        {
            return Err(FlashError::Refused(format!(
                "the chip on {} reads its MAC address as {mac} from its eFuses, and this write was aimed at \
                 {named}: it is another chip.\n\nNothing was erased.",
                self.port.describe()
            )));
        }
        self.chip.describes(revision).map_err(|why| {
            FlashError::Refused(format!("{}: {why}.\n\nNothing was erased.", self.port.describe()))
        })?;
        Ok(PartIdentity { value: mac.value(), what: MAC_SETTLES })
    }

    /// Nothing: the write's declaration erases the sectors the image covers, and the ROM takes no
    /// erase of its own before it.
    fn erase(&mut self, _image: &Image<'_>) -> Result<(), FlashError> {
        Ok(())
    }

    /// Write `image` at its flash offset as a compressed stream the ROM inflates, then compare the
    /// ROM's MD5 of the flash it wrote with the image's, and reset the chip into the image.
    fn program(&mut self, image: &Image<'_>) -> Result<(), FlashError> {
        let mut session = Session::write_flash_compressed(
            self.connector,
            Dialect::from_row(self.rom_serial),
            self.flash,
            image.base,
            image.bytes.to_vec(),
            deflate::Method::Fixed,
        );
        let mut declared = None;
        let outcome = drive_timed(&mut session, &mut self.port, &mut |_| {}, &mut |command, took| {
            if matches!(command, Command::FlashBegin | Command::FlashDeflBegin) {
                declared = Some(took);
            }
        });
        if declared.is_some() {
            self.declaration_answered_in = declared;
        }
        match outcome {
            Outcome::Verified { .. } => Ok(()),
            Outcome::Transport(problem) if session.verified() => {
                self.reset_failed = Some(problem);
                Ok(())
            }
            other => Err(self.stopped(other, "writing the image", true)),
        }
    }

    /// `None`: the ROM has no command that returns the flash's bytes. What the write gets instead is
    /// the ROM's MD5 of the flash it wrote, which [`program`](FlashBackend::program) compares with the
    /// image's.
    fn read_back(&mut self, _image: &Image<'_>) -> Option<Result<Vec<u8>, FlashError>> {
        None
    }

    /// The write's own closing reset has started the image; this reports a port that failed during
    /// that reset.
    fn finish(&mut self) -> Result<(), FlashError> {
        match self.reset_failed.take() {
            None => Ok(()),
            Some(problem) => Err(FlashError::Refused(format!(
                "the image was written, and the ROM's MD5 of the flash it wrote matched it. Then the serial \
                 port {} failed during the reset that starts the program: {problem}\n\
                 If the program does not run, press the board's RESET button.",
                self.port.describe()
            ))),
        }
    }
}

/// The serial port that reaches the chip named by `requested`, else by `environment`, among `ports`:
/// the port of the USB-Serial-JTAG controller whose USB serial number is that MAC address, or the
/// only such port when nothing is named. Returns the port's name and the chip's MAC address.
///
/// **Several and none named is refused, naming each.** A write to the wrong board succeeds and
/// reports nothing, so the ladder never guesses.
///
/// # Errors
/// No such port, several and none named, and a controller whose serial number is not a MAC address,
/// each worded for a reader.
pub fn serial_port_among(ports: &[PortInfo], requested: Option<&str>, environment: Selector) -> Result<(String, Mac), String> {
    let candidates: Vec<(Candidate, &str)> = ports
        .iter()
        .filter_map(|port| {
            let usb = port.usb.as_ref()?;
            ((usb.vendor_id, usb.product_id) == (ESPRESSIF_VID, USB_SERIAL_JTAG_PID)).then(|| {
                let candidate = Candidate {
                    vendor_id: usb.vendor_id,
                    product_id: usb.product_id,
                    serial: usb.serial_number.clone(),
                };
                (candidate, port.name.as_str())
            })
        })
        .collect();
    let listed: Vec<Candidate> = candidates.iter().map(|(candidate, _)| candidate.clone()).collect();
    let selector = Selector::named_or(requested, environment);
    let attached = || match lamella_probe_core::selection::distinct_names(&listed).as_slice() {
        [] => String::from("No USB-Serial-JTAG controller's serial port is attached."),
        names => format!("Attached: {}.", names.join(", ")),
    };
    let serial = match choose(&listed, &selector) {
        Selection::Unique(Some(serial)) => serial,
        Selection::Unique(None) => {
            return Err(String::from(
                "the USB-Serial-JTAG controller attached reports no USB serial number, so the chip's MAC \
                 address cannot be checked.\n\nNothing was written.",
            ));
        }
        Selection::NotFound => {
            return Err(match &selector.serial {
                Some(serial) => format!(
                    "no USB-Serial-JTAG controller's serial port has the USB serial number {serial}. {}\n\n\
                     Nothing was written.",
                    attached()
                ),
                None => String::from(
                    "no USB-Serial-JTAG controller's serial port (303a:1001) is attached. Connect the board by \
                     the USB connector wired to the chip's own USB pins.\n\nNothing was written.",
                ),
            });
        }
        Selection::Ambiguous(names) => {
            return Err(format!(
                "{} chips with a USB-Serial-JTAG controller are attached and none was named: {}.\n\
                 Name one by its MAC address with --probe <MAC>, or set LAMELLA_PROBE_SERIAL. This is not \
                 guessed at: a write to the wrong board succeeds and reports nothing.\n\nNothing was written.",
                names.len(),
                names.join(", ")
            ));
        }
    };
    let Some(mac) = Mac::from_usb_serial(&serial) else {
        return Err(format!(
            "the USB-Serial-JTAG controller's USB serial number is {serial}, which is not a MAC address, \
             and the controller gives the chip's MAC address there.\n\nNothing was written."
        ));
    };
    let named: Vec<&str> = candidates
        .iter()
        .filter(|(candidate, _)| candidate.serial.as_deref().is_some_and(|found| found.eq_ignore_ascii_case(&serial)))
        .map(|(_, name)| *name)
        .collect();
    match named.as_slice() {
        [name] => Ok(((*name).to_owned(), mac)),
        names => Err(format!(
            "the chip {mac} presents {} serial ports ({}), where its controller has one, so which reaches its \
             ROM is not known.\n\nNothing was written.",
            names.len(),
            names.join(", ")
        )),
    }
}

/// [`serial_port_among`] over the serial ports attached now, with [`lamella_probe_core::selection::
/// PROBE_SERIAL_ENV`] as the name when `requested` names none; the port opened at [`ROM_BAUD`].
///
/// # Errors
/// As [`serial_port_among`], a port list the operating system cannot give, and a port that does
/// not open.
pub fn open_serial_port(requested: Option<&str>) -> Result<(lamella_esp_serial_host::NativePort, Mac), String> {
    let ports = lamella_serial_port::list().map_err(|why| format!("listing the serial ports: {why}"))?;
    let (name, mac) = serial_port_among(&ports, requested, Selector::from_environment())?;
    let port = lamella_esp_serial_host::NativePort::open(&name, &lamella_serial_port::Settings::new(ROM_BAUD))
        .map_err(|why| format!("opening {name}, the serial port of the chip {mac}: {why}\n\nNothing was written."))?;
    Ok((port, mac))
}

/// What a chip's MAC address settles when its eFuses are read through the chip's Debug Module.
const JTAG_MAC_SETTLES: &str =
    "the chip's MAC address, which its eFuses hold, read through its Debug Module: it names this one chip";

/// A chip reached through its USB-Serial-JTAG controller's JTAG interface, as [`EspJtag`] writes it:
/// the MAC address its eFuses hold, the SPI flash beside it, and the reset that starts it.
///
/// Each flash call is one session with the flash: the chip reset with its hart halted at the reset
/// vector, the flash routines staged in its RAM, and every register the session changed written back
/// at its end, with the hart left halted. So no image runs between two calls, and
/// [`run`](JtagChip::run) is what starts one.
pub trait JtagChip {
    /// The MAC address the chip's eFuses hold, read through its Debug Module.
    ///
    /// # Errors
    /// When the eFuses cannot be read.
    fn mac(&mut self) -> Result<Mac, String>;

    /// The flash's JEDEC identification: its manufacturer, memory type and capacity bytes.
    ///
    /// # Errors
    /// When the session or the read fails.
    fn flash_identification(&mut self) -> Result<[u8; 3], String>;

    /// Erases the `len` bytes from `offset`, both whole sectors of [`SECTOR_SIZE`] bytes.
    ///
    /// # Errors
    /// When the session or the erase fails.
    fn erase(&mut self, offset: u32, len: u32) -> Result<(), String>;

    /// Programs `data` into erased flash from `offset`.
    ///
    /// # Errors
    /// When the session or a page program fails.
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), String>;

    /// Reads the flash from `offset` into `out`.
    ///
    /// # Errors
    /// When the session or the read fails.
    fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), String>;

    /// Resets the chip to run what its flash holds, and lets its Debug Module go.
    ///
    /// # Errors
    /// When the reset or the release fails.
    fn run(&mut self) -> Result<(), String>;

    /// The connection, as a person reads it.
    fn describe(&self) -> String;
}

/// An Espressif chip's flash, written over the chip's own JTAG: through its USB-Serial-JTAG
/// controller's JTAG interface to its RISC-V Debug Module, which runs routines from the chip's RAM that
/// drive the SPI flash beside it.
///
/// [`identify`](FlashBackend::identify) reads the chip's MAC address from its eFuses and refuses a
/// chip other than the one named. [`erase`](FlashBackend::erase) refuses an image that does not fit
/// the board's flash, and a flash that gives no identification, before anything is erased; it erases
/// the whole sectors the image covers. Every byte written is read back, and the chip is reset to run
/// the image only after that.
pub struct EspJtag<C: JtagChip> {
    target: C,
    boot: Boot,
    flash_size: u32,
    named: Option<Mac>,
}

impl<C: JtagChip> EspJtag<C> {
    /// A route to the flash beside the chip reached as `target`, on a board whose flash is
    /// `flash_size` bytes; `boot` is where the chip's ROM boots an image from, as
    /// [`jtag_route_facts`] gives it, and `named` is the MAC address the controller was chosen by,
    /// which the chip must read from its eFuses.
    pub fn new(target: C, boot: Boot, flash_size: u32, named: Option<Mac>) -> Self {
        EspJtag { target, boot, flash_size, named }
    }

    /// A refusal that says, after `why`, that nothing was erased.
    fn before_erasing(why: String) -> FlashError {
        FlashError::Refused(format!("{why}\n\nNothing was erased."))
    }
}

impl<C: JtagChip> FlashBackend for EspJtag<C> {
    fn mechanism(&self) -> &'static str {
        "the chip's own JTAG, over its USB-Serial-JTAG controller"
    }

    /// The flash offset the chip's ROM boots from, which is where an image for it is written.
    fn flash_base(&self) -> u32 {
        self.boot.flash_offset
    }

    /// The chip's MAC address, read from its eFuses through its Debug Module, refused unless it is
    /// the one the controller was chosen by.
    fn identify(&mut self) -> Result<PartIdentity, FlashError> {
        let mac = self.target.mac().map_err(|why| {
            Self::before_erasing(format!("reading the chip's MAC address from its eFuses over {}: {why}", self.target.describe()))
        })?;
        if let Some(named) = self.named
            && named != mac
        {
            return Err(Self::before_erasing(format!(
                "the chip behind {} reads its MAC address as {mac} from its eFuses, and this write was aimed at \
                 {named}: it is another chip.",
                self.target.describe()
            )));
        }
        Ok(PartIdentity { value: mac.value(), what: JTAG_MAC_SETTLES })
    }

    /// Erases the whole sectors `image` covers, once the image is found to fit the board's flash and
    /// the flash gives its identification.
    fn erase(&mut self, image: &Image<'_>) -> Result<(), FlashError> {
        let end = u64::from(image.base) + image.bytes.len() as u64;
        if end > u64::from(self.flash_size) {
            return Err(Self::before_erasing(format!(
                "the image ends at {end:#x} of the flash, and this board's flash holds {} bytes.",
                self.flash_size
            )));
        }
        if !image.base.is_multiple_of(SECTOR_SIZE) {
            return Err(Self::before_erasing(format!(
                "the image begins at {:#x} of the flash, which is not the start of a {SECTOR_SIZE}-byte sector.",
                image.base
            )));
        }
        let id = self.target.flash_identification().map_err(|why| {
            Self::before_erasing(format!(
                "asking the flash beside the chip for its identification over {}: {why}",
                self.target.describe()
            ))
        })?;
        if id == [0x00; 3] || id == [0xFF; 3] {
            return Err(Self::before_erasing(format!(
                "the flash beside the chip gives no identification over {}: it reads {:02X} {:02X} {:02X}.",
                self.target.describe(),
                id[0],
                id[1],
                id[2]
            )));
        }
        let len = (image.bytes.len() as u32).div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        self.target.erase(image.base, len).map_err(|why| {
            FlashError::Refused(format!(
                "erasing {len} bytes of flash from {:#x} over {}: {why}",
                image.base,
                self.target.describe()
            ))
        })
    }

    fn program(&mut self, image: &Image<'_>) -> Result<(), FlashError> {
        self.target.program(image.base, image.bytes).map_err(|why| {
            FlashError::Refused(format!(
                "programming the flash from {:#x} over {}: {why}",
                image.base,
                self.target.describe()
            ))
        })
    }

    fn read_back(&mut self, image: &Image<'_>) -> Option<Result<Vec<u8>, FlashError>> {
        let mut bytes = vec![0; image.bytes.len()];
        Some(self.target.read(image.base, &mut bytes).map(|()| bytes).map_err(|why| {
            FlashError::Refused(format!(
                "reading the flash back from {:#x} over {}: {why}",
                image.base,
                self.target.describe()
            ))
        }))
    }

    /// Resets the chip to run the image, and lets its Debug Module go.
    fn finish(&mut self) -> Result<(), FlashError> {
        self.target.run().map_err(|why| {
            FlashError::Refused(format!(
                "the image was written and read back. Then the chip behind {} could not be started: {why}\n\
                 If the program does not run, press the board's RESET button.",
                self.target.describe()
            ))
        })
    }
}

/// The chip behind an attached USB-Serial-JTAG controller, reached through its JTAG interface, as
/// [`open_usb_jtag`] opens it.
pub struct UsbJtagChip {
    target: UsbTarget,
    chip: &'static EspChip,
    flash: JtagFlash,
    serial: String,
}

impl UsbJtagChip {
    /// One session with the flash around `action`, from the reset that halts the hart to every
    /// register the session changed written back; a failure of `action` is reported before one of
    /// the write-back.
    fn session<R>(
        &mut self,
        action: impl FnOnce(&mut SpiFlash<'_, UsbTarget>) -> Result<R, lamella_esp_usb_jtag::flash::FlashError>,
    ) -> Result<R, String> {
        let mut flash = SpiFlash::attach(&mut self.target, self.chip, &self.flash)
            .map_err(|why| format!("the session with the flash could not begin: {why}"))?;
        let result = action(&mut flash);
        let finished = flash.finish();
        let value = result.map_err(|why| why.to_string())?;
        finished.map_err(|why| format!("the registers the session changed could not all be written back: {why}"))?;
        Ok(value)
    }
}

impl JtagChip for UsbJtagChip {
    fn mac(&mut self) -> Result<Mac, String> {
        let identity =
            lamella_esp_usb_jtag::chip::read_identity(self.target.dm(), self.chip).map_err(|why| why.to_string())?;
        Ok(Mac(identity.mac))
    }

    fn flash_identification(&mut self) -> Result<[u8; 3], String> {
        self.session(|flash| flash.read_identification())
    }

    fn erase(&mut self, offset: u32, len: u32) -> Result<(), String> {
        self.session(|flash| flash.erase(offset, len))
    }

    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), String> {
        self.session(|flash| flash.program(offset, data))
    }

    fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), String> {
        self.session(|flash| flash.read(offset, out))
    }

    fn run(&mut self) -> Result<(), String> {
        self.target.reset_and_run().map_err(|why| format!("the reset failed: {why}"))?;
        self.target
            .dm()
            .dmi_mut()
            .dmi_write(reg::DMCONTROL, 0)
            .map_err(|why| format!("the chip's Debug Module could not be let go: {why}"))
    }

    fn describe(&self) -> String {
        format!("the USB-Serial-JTAG controller {}", self.serial)
    }
}

/// The chip behind the USB-Serial-JTAG controller named by `requested`, else by
/// `LAMELLA_PROBE_SERIAL`, else the only one attached, reached through the controller's JTAG
/// interface: its JTAG chain read, its Debug Module brought up with the system bus reached, and the
/// MAC address its eFuses hold checked against the controller's USB serial number
/// ([`lamella_esp_usb_jtag::usb::open_chip`]). Refused unless the chip is `chip`, whose flash `flash`
/// reaches, as [`jtag_route_facts`] gives it. Returns the chip and its MAC address.
///
/// # Errors
/// The first step that failed, worded for a reader; several controllers and none named are refused,
/// each named.
pub fn open_usb_jtag(requested: Option<&str>, chip: &'static EspChip, flash: JtagFlash) -> Result<(UsbJtagChip, Mac), String> {
    let (mut target, identity) = lamella_esp_usb_jtag::usb::open_chip(requested).map_err(|why| why.to_string())?;
    if identity.chip != *chip {
        return Err(format!(
            "the USB-Serial-JTAG controller {} reaches an {}, and this board's chip is an {}.\n\nNothing was erased.",
            identity.mac_string(),
            identity.chip.name,
            chip.name
        ));
    }
    target.init_mem().map_err(|why| format!("the chip's system bus could not be reached: {why}"))?;
    let mac = Mac(identity.mac);
    Ok((UsbJtagChip { target, chip, flash, serial: identity.mac_string() }, mac))
}

#[cfg(test)]
mod tests;
