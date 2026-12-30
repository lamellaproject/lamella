//! The Espressif routes: an Espressif chip's flash written through the chip's own ROM, over the
//! serial port its USB-Serial-JTAG controller presents, and the port found by the chip's MAC address;
//! or over the chip's own JTAG, through the same controller's JTAG interface.
//!
//! A chip with a USB-Serial-JTAG controller is reached through the board's USB connector with no
//! probe: the controller's USB serial number is the chip's MAC address, which names that one chip.
//! Its serial port reaches the ROM's download mode, and its JTAG interface the chip's RISC-V Debug
//! Module, which runs routines from the chip's RAM that drive the SPI flash beside it.

#[cfg(test)]
pub(crate) mod boards;
mod layout;
mod rom;

/// The chips these routes write, and the address that names one, as the chip table states them.
pub use lamella_esp_chip::{EspChip, Mac, ESP32_C6};
/// A board's flash, as an Espressif route carries it: its size, and the mode and clock an image's
/// header asks the chip's ROM for.
pub use lamella_esp_image::{FlashSettings, FlashSize, SpiMode};
use lamella_esp_chip::{Boot, JtagFlash, RomSerial, ESPRESSIF_VID, USB_SERIAL_JTAG_PID};
use lamella_esp_image::read::{self, Starter};
use lamella_esp_serial::session::Dialect;
use lamella_esp_serial::{Connector, FlashParams};
use lamella_esp_serial_host::{Outcome, Port};
use lamella_esp_usb_jtag::flash::{SpiFlash, SECTOR_SIZE};
use lamella_esp_usb_jtag::usb::UsbTarget;
use lamella_flash_backend::{flash, Allow, FlashBackend, FlashError, Image, PartIdentity, Report, Verification, VerifyPolicy};
use lamella_probe_core::selection::{choose, Candidate, Selection, Selector};
use lamella_probe_core::TargetAccess;
use lamella_riscv_debug::{reg, Dmi};
use lamella_serial_port::PortInfo;

use crate::region::{RegionOutcome, RegionSpan, RegionsReport};
use layout::Layout;
use rom::{Identity, Loader, Stopped};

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

/// What works out the digest that a write through the ROM is checked by.
const ROM_HASHED: &str = "the chip's ROM";

/// What a write that stopped part way leaves, and what to do about it.
const HALF_WRITTEN: &str = "The flash may hold only a part of what was to be written, so the board was not started. Write it again.";

/// An Espressif chip's flash, written by the chip's ROM over a serial port.
///
/// The ROM erases the sectors a write declares, and inflates the compressed image as it writes it. It then reads
/// what it wrote back from the flash and answers its MD5, which the write compares with the image's before it reports
/// success. It hands the flash's own bytes over too, 64 at a time. That is enough for a header or a table, which this
/// route reads before it writes, and too slow for a whole image. So [`read_back`](FlashBackend::read_back) answers
/// `None`, and [`compared_digest`](FlashBackend::compared_digest) says what the write was checked by.
///
/// [`identify`](FlashBackend::identify) asks the ROM which chip it is in, and then for the chip's MAC address and its
/// revision, before anything is erased. It refuses a chip other than the one named: the port was chosen by its USB
/// serial number, and the chip behind it must read the same address from its eFuses. It also refuses a chip of a
/// revision that the chip table does not describe, which an image made for the chip may not start on.
///
/// Everything goes through one visit of the ROM's loader. A board that is refused is started again as it was, as long
/// as nothing in its flash was touched. After a write that stopped part way the chip stays in the loader, so that
/// nothing half written starts.
pub struct EspRomSerial<'s, P: Port> {
    loader: Loader<P>,
    chip: &'static EspChip,
    boot: Boot,
    flash_size: u32,
    named: Option<Mac>,
    /// What the ROM answered, once it was asked.
    identity: Option<Identity>,
    /// What the flash holds, once it was looked at.
    layout: Option<Layout>,
    /// The flash offset the image is written from: the one the chip's ROM boots from, until
    /// [`write`](EspRomSerial::write) finds another.
    base: u32,
    held: bool,
    say: Option<&'s mut dyn FnMut(&str)>,
}

impl<'s, P: Port> EspRomSerial<'s, P> {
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
        EspRomSerial {
            loader: Loader::new(port, connector, Dialect::from_row(chip, rom_serial), flash),
            chip,
            boot,
            flash_size: flash.total_size,
            named,
            identity: None,
            layout: None,
            base: boot.flash_offset,
            held: false,
            say: None,
        }
    }

    /// The same route, which gives `say` each line that a person is told while it writes.
    #[must_use]
    pub fn saying(mut self, say: &'s mut dyn FnMut(&str)) -> Self {
        self.say = Some(say);
        self
    }

    /// Gives the port back.
    pub fn into_port(self) -> P {
        self.loader.into_port()
    }

    /// Writes `image` to its place, which its own header and the board's flash give, has the ROM check it, and starts
    /// the chip. `stated` is the offset that the image's record gives, where it has one.
    ///
    /// A program for a bootloader goes into the partition that the board's bootloader starts, and leaves the
    /// bootloader, its partition table and every other partition as they are. What the chip's ROM starts goes to the
    /// offset the ROM boots from. What the write keeps and what it replaces is said before anything is erased.
    ///
    /// # Errors
    /// Another chip than the one meant or than `allow` names, a chip of a revision that the image does not run on, an
    /// image with no place in the flash, and a write that fails.
    pub fn write(&mut self, image: &[u8], stated: Option<u32>, allow: &Allow) -> Result<Report, FlashError> {
        let written = self.permitted(allow).and_then(|_| self.place(image, stated)).and_then(|base| {
            flash(self, &Image { bytes: image, base }, VerifyPolicy::ReadBack, allow)
        });
        self.loader.let_go();
        written
    }

    /// What the chip's flash holds, as a write looks at it before it erases anything, a line at a time in a person's
    /// words: the bootloader, the partition table with its partitions, and the program that starts. Nothing is erased or
    /// written, and the chip is started again as it was.
    ///
    /// # Errors
    /// Another chip than the one meant, and a flash that cannot be read.
    pub fn look(&mut self) -> Result<Vec<String>, FlashError> {
        let layout = self.known().and_then(|_| self.looked_at());
        self.loader.let_go();
        layout.map(|layout| layout.told())
    }

    /// Which chip is on the port, where `allow` names it.
    fn permitted(&mut self, allow: &Allow) -> Result<PartIdentity, FlashError> {
        let found = self.identify()?;
        if allow.permits(&found) { Ok(found) } else { Err(FlashError::NotAllowed { found }) }
    }

    /// The refusal for a job that ended in `outcome` while `doing`, saying that nothing was erased where nothing was.
    fn stopped(&self, outcome: Stopped, doing: &str) -> FlashError {
        let port = self.loader.port().describe();
        let why = match *outcome {
            Outcome::Refused(error) => format!("{doing} on {port}: {error}"),
            Outcome::Transport(problem) => format!("{doing}: the serial port {port} failed: {problem}"),
            _ => format!("{doing} on {port}: the ROM's session ended in the answer to another question"),
        };
        self.refused(why)
    }

    /// A refusal that says, after `why`, that nothing was erased, or what a write that stopped part way leaves.
    fn refused(&self, why: String) -> FlashError {
        FlashError::Refused(format!("{why}\n\n{}", if self.loader.touched() { HALF_WRITTEN } else { "Nothing was erased." }))
    }

    /// Which chip is on the port, asked once, and refused unless it is the one meant.
    fn known(&mut self) -> Result<Identity, FlashError> {
        if let Some(identity) = self.identity {
            return Ok(identity);
        }
        let identity = match self.loader.identify(self.chip) {
            Ok(identity) => identity,
            Err(outcome) => return Err(self.stopped(outcome, "asking the chip's ROM which chip it is")),
        };
        let mac = Mac(identity.mac);
        if let Some(named) = self.named
            && named != mac
        {
            return Err(self.refused(format!(
                "the chip on {} reads its MAC address as {mac} from its eFuses, and this write was aimed at {named}: it \
                 is another chip.",
                self.loader.port().describe()
            )));
        }
        if let Err(why) = self.chip.describes(identity.revision) {
            return Err(self.refused(format!("{}: {why}.", self.loader.port().describe())));
        }
        if identity.security.flash_encryption() {
            return Err(self.refused(format!(
                "the chip on {} has its flash encryption on, so it decrypts all that it reads from its flash. This \
                 build writes an image as it is, and the program would not start.",
                self.loader.port().describe()
            )));
        }
        if identity.security.secure_boot() {
            let said = format!(
                "The chip on {} has secure boot on, so it starts only an image that is signed with its key. This write \
                 does not check whether the image is.",
                self.loader.port().describe()
            );
            self.tell(&said);
        }
        self.identity = Some(identity);
        Ok(identity)
    }

    /// What the board's flash holds, looked at once.
    fn looked_at(&mut self) -> Result<Layout, FlashError> {
        if let Some(layout) = &self.layout {
            return Ok(layout.clone());
        }
        let (chip, size, loader) = (self.chip, self.flash_size, &mut self.loader);
        let mut stopped = None;
        let found = layout::find(chip, size, &mut |offset, len| {
            loader.read(offset, len).map_err(|outcome| {
                stopped = Some(outcome);
                String::new()
            })
        });
        match (found, stopped) {
            (_, Some(outcome)) => Err(self.stopped(outcome, "looking at what the board's flash holds")),
            (Err(why), None) => Err(self.refused(format!("{why}."))),
            (Ok(layout), None) => {
                self.layout = Some(layout.clone());
                Ok(layout)
            }
        }
    }

    /// Settles where `image` goes, by its own header and by what the board's flash holds, and says what the write
    /// keeps there and what it replaces. Nothing is erased.
    fn place(&mut self, image: &[u8], stated: Option<u32>) -> Result<u32, FlashError> {
        let identity = self.known()?;
        let starter = starter_of(self.chip, image, identity.revision).map_err(|why| self.refused(why))?;
        let layout = self.looked_at()?;
        let place = layout::place(&self.boot, &layout, starter, image.len(), stated).map_err(|why| self.refused(format!("{why}.")))?;
        if let Some(said) = &place.said {
            self.tell(said);
        }
        self.base = place.base;
        Ok(place.base)
    }

    fn tell(&mut self, line: &str) {
        if let Some(say) = &mut self.say {
            say(line);
        }
    }

    /// Writes `regions`, each a span of its own, in order of their places, and then `image`, where there is one, as
    /// [`write`](EspRomSerial::write) does, and starts the chip. What the flash holds already is left as it is. A
    /// region's directory, its first [`RegionSpan::header`] bytes, is erased before the rest of the region is
    /// written, and written after it, so a write that stops part way leaves no directory.
    ///
    /// # Errors
    /// Everything that [`write`](EspRomSerial::write) refuses, and a region that would cover a partition of the board's
    /// own table or the image.
    pub fn write_regions(
        &mut self,
        image: Option<&[u8]>,
        stated: Option<u32>,
        regions: &[RegionSpan],
        allow: &Allow,
    ) -> Result<RegionsReport, FlashError> {
        let written = self.regions_then_image(image, stated, regions, allow);
        self.loader.let_go();
        written
    }

    /// [`write_regions`](EspRomSerial::write_regions), up to its end or to what stopped it.
    fn regions_then_image(
        &mut self,
        image: Option<&[u8]>,
        stated: Option<u32>,
        regions: &[RegionSpan],
        allow: &Allow,
    ) -> Result<RegionsReport, FlashError> {
        let part = self.permitted(allow)?;
        let base = image.map(|image| self.place(image, stated)).transpose()?;
        let layout = self.looked_at()?;
        let span = image.zip(base).map(|(image, base)| (base, base + image.len() as u32));
        let mut order: Vec<&RegionSpan> = regions.iter().collect();
        order.sort_by_key(|region| region.base);
        for region in &order {
            layout::clear_of(region, &layout, span).map_err(|why| self.refused(format!("{why}.")))?;
        }
        let mut report = RegionsReport { image: None, part: Some(part.clone()), regions: Vec::new() };
        for region in order {
            let outcome = self.write_region(region)?;
            report.regions.push((region.name.clone(), outcome));
        }
        if let Some((bytes, base)) = image.zip(base) {
            self.program(&Image { bytes, base })?;
        }
        self.finish()?;
        report.image = image.zip(base).map(|(bytes, base)| Report {
            mechanism: self.mechanism(),
            identity: part,
            base,
            bytes: bytes.len(),
            held: self.held,
            verification: Verification::Digest(ROM_HASHED),
        });
        Ok(report)
    }

    /// Writes one region: nothing where the flash holds it, and else its directory first and last.
    fn write_region(&mut self, region: &RegionSpan) -> Result<RegionOutcome, FlashError> {
        let doing = format!("writing the region {}", region.name);
        let runs = match self.loader.differing(region.base, &region.bytes) {
            Ok(runs) => runs,
            Err(outcome) => return Err(self.stopped(outcome, &doing)),
        };
        if runs.is_empty() {
            return Ok(RegionOutcome::Held);
        }
        let header = (region.header as usize).min(region.bytes.len());
        let erased = vec![0xFF; header];
        let rest: Vec<_> = runs.into_iter().map(|run| run.start.max(header)..run.end).filter(|run| !run.is_empty()).collect();
        self.tell(&format!("{doing}: {} B of it, and its directory", rest.iter().map(|run| run.len()).sum::<usize>()));
        let mut quiet = |_: &str| {};
        let mut steps = || -> Result<rom::Brought, Stopped> {
            self.loader.write(region.base, &erased, &[0..header], &mut quiet)?;
            let say: &mut dyn FnMut(&str) = match &mut self.say {
                Some(say) => &mut **say,
                None => &mut quiet,
            };
            let rest = self.loader.write(region.base, &region.bytes, &rest, say)?;
            let directory = self.loader.write(region.base, &region.bytes, &[0..header], &mut |_| {})?;
            Ok(rom::Brought { sectors: rest.sectors + directory.sectors, bytes: rest.bytes + directory.bytes })
        };
        match steps() {
            Ok(brought) => Ok(RegionOutcome::Written { sectors: brought.sectors, bytes: brought.bytes }),
            Err(outcome) => Err(self.stopped(outcome, &doing)),
        }
    }
}

/// What starts `image` on `chip` of the revision `revision`.
///
/// # Errors
/// Bytes that nothing on the chip starts, and an image for other revisions of it, in a reader's words.
fn starter_of(chip: &EspChip, image: &[u8], revision: (u8, u8)) -> Result<Starter, String> {
    let (starter, header) = read::starter(chip, image).map_err(|why| format!("the image does not start: {why}."))?;
    if let Some(header) = &header
        && !header.runs_on(revision, starter)
    {
        return Err(format!(
            "the image is built for the revisions {} of the {}, and this chip is of revision v{}.{}, so it would not \
             start.",
            header.revisions, chip.name, revision.0, revision.1
        ));
    }
    Ok(starter)
}

impl<P: Port> FlashBackend for EspRomSerial<'_, P> {
    fn mechanism(&self) -> &'static str {
        match self.loader.connector() {
            Connector::ChipUsbSerial => "the chip's ROM, over the serial port of its USB-Serial-JTAG controller",
            Connector::UartBridge => "the chip's ROM, over the board's USB-to-UART bridge",
        }
    }

    /// The flash offset the image is written from, which [`write`](EspRomSerial::write) settles.
    fn flash_base(&self) -> u32 {
        self.base
    }

    /// The chip's MAC address, which the ROM reads from its eFuses, refused unless it is the one the
    /// port was chosen by, and unless the chip is of a revision its row describes. Nothing is attached,
    /// erased or written, and the chip stays in download mode.
    fn identify(&mut self) -> Result<PartIdentity, FlashError> {
        self.known().map(|identity| PartIdentity { value: Mac(identity.mac).value(), what: MAC_SETTLES })
    }

    /// Nothing: the write's declaration erases the sectors the image covers, and the ROM takes no
    /// erase of its own before it.
    fn erase(&mut self, _image: &Image<'_>) -> Result<(), FlashError> {
        Ok(())
    }

    /// Makes the flash hold `image`: the ROM's digests say which of its 64 KiB blocks differ, those are written as
    /// compressed streams that the ROM inflates, and a digest of each is compared after it.
    fn program(&mut self, image: &Image<'_>) -> Result<(), FlashError> {
        let mut quiet = |_: &str| {};
        let say: &mut dyn FnMut(&str) = match &mut self.say {
            Some(say) => &mut **say,
            None => &mut quiet,
        };
        match self.loader.bring(image.base, image.bytes, say) {
            Ok(brought) => {
                self.held = brought.sectors == 0;
                Ok(())
            }
            Err(outcome) => Err(self.stopped(outcome, "writing the image")),
        }
    }

    /// `None`: the ROM hands the flash's bytes over too slowly for an image. It is asked for their digest instead,
    /// which [`program`](FlashBackend::program) compares with the image's.
    fn read_back(&mut self, _image: &Image<'_>) -> Option<Result<Vec<u8>, FlashError>> {
        None
    }

    fn compared_digest(&self) -> Option<&'static str> {
        Some(ROM_HASHED)
    }

    fn held_already(&self) -> bool {
        self.held
    }

    /// Resets the chip into what its flash holds.
    fn finish(&mut self) -> Result<(), FlashError> {
        self.loader.leave().map_err(|problem| {
            FlashError::Refused(format!(
                "the image was written, and the ROM's MD5 of the flash it wrote matched it. Then the serial \
                 port {} failed during the reset that starts the program: {problem}\n\
                 If the program does not run, press the board's RESET button.",
                self.loader.port().describe()
            ))
        })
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
/// the image only after that. A board that is refused is started again as it was, as long as nothing in its flash
/// was touched.
pub struct EspJtag<C: JtagChip> {
    target: C,
    chip: &'static EspChip,
    boot: Boot,
    flash_size: u32,
    named: Option<Mac>,
    /// The flash offset the image is written from: the one the chip's ROM boots from, until
    /// [`write`](EspJtag::write) finds another.
    base: u32,
    /// Which chip is on the controller, once it was asked.
    identity: Option<PartIdentity>,
    /// Whether a session with the flash left the chip halted, and nothing started it since.
    halted: bool,
    /// Whether something in the flash may have been erased.
    touched: bool,
}

/// How much of the flash's start [`EspJtag::write`] reads at once: every place where a bootloader and a partition table
/// can lie. Each read is a session with the flash of its own, so one read of it all takes less time than many.
const LOOKED_AT: u32 = 0x2_1000;

impl<C: JtagChip> EspJtag<C> {
    /// A route to the flash beside `chip`, reached as `target`, on a board whose flash is
    /// `flash_size` bytes; `boot` is where the chip's ROM boots an image from, as
    /// [`jtag_route_facts`] gives it, and `named` is the MAC address the controller was chosen by,
    /// which the chip must read from its eFuses.
    pub fn new(target: C, chip: &'static EspChip, boot: Boot, flash_size: u32, named: Option<Mac>) -> Self {
        EspJtag { target, chip, boot, flash_size, named, base: boot.flash_offset, identity: None, halted: false, touched: false }
    }

    /// Writes `image` to its place on a chip of the revision `revision`, as [`EspRomSerial::write`] does, reads it
    /// back, and starts the chip. `say` takes what a person is told before anything is erased.
    ///
    /// # Errors
    /// As [`EspRomSerial::write`].
    pub fn write(
        &mut self,
        image: &[u8],
        stated: Option<u32>,
        revision: (u8, u8),
        allow: &Allow,
        say: &mut dyn FnMut(&str),
    ) -> Result<Report, FlashError> {
        let written = self
            .identify()
            .and_then(|found| if allow.permits(&found) { Ok(()) } else { Err(FlashError::NotAllowed { found }) })
            .and_then(|()| self.place(image, stated, revision, say))
            .and_then(|base| flash(self, &Image { bytes: image, base }, VerifyPolicy::ReadBack, allow));
        if self.halted && !self.touched {
            let _ = self.start();
        }
        written
    }

    /// Resets the chip to run what its flash holds, and lets its Debug Module go.
    fn start(&mut self) -> Result<(), String> {
        self.halted = false;
        self.target.run()
    }

    /// Settles where `image` goes on a chip of the revision `revision`, and says what the write keeps in the flash and
    /// what it replaces. Nothing is erased.
    fn place(
        &mut self,
        image: &[u8],
        stated: Option<u32>,
        revision: (u8, u8),
        say: &mut dyn FnMut(&str),
    ) -> Result<u32, FlashError> {
        let starter = starter_of(self.chip, image, revision).map_err(Self::before_erasing)?;
        let start = self.look(0, LOOKED_AT.min(self.flash_size))?;
        let layout = layout::find(self.chip, self.flash_size, &mut |offset, len| {
            match start.get(offset as usize..(offset + len) as usize) {
                Some(bytes) => Ok(bytes.to_vec()),
                None => self.look(offset, len).map_err(|why| why.to_string()),
            }
        })
        .map_err(|why| Self::before_erasing(format!("{why}.")))?;
        let place = layout::place(&self.boot, &layout, starter, image.len(), stated).map_err(|why| Self::before_erasing(format!("{why}.")))?;
        if let Some(said) = &place.said {
            say(said);
        }
        self.base = place.base;
        Ok(place.base)
    }

    /// The `len` bytes of the flash from `offset`.
    fn look(&mut self, offset: u32, len: u32) -> Result<Vec<u8>, FlashError> {
        let mut bytes = vec![0; len as usize];
        self.halted = true;
        match self.target.read(offset, &mut bytes) {
            Ok(()) => Ok(bytes),
            Err(why) => Err(Self::before_erasing(format!(
                "looking at what the board's flash holds, over {}: {why}",
                self.target.describe()
            ))),
        }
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

    /// The flash offset the image is written from, which [`write`](EspJtag::write) settles.
    fn flash_base(&self) -> u32 {
        self.base
    }

    /// The chip's MAC address, read from its eFuses through its Debug Module, refused unless it is
    /// the one the controller was chosen by.
    fn identify(&mut self) -> Result<PartIdentity, FlashError> {
        if let Some(identity) = &self.identity {
            return Ok(identity.clone());
        }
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
        let identity = PartIdentity { value: mac.value(), what: JTAG_MAC_SETTLES };
        self.identity = Some(identity.clone());
        Ok(identity)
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
        self.halted = true;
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
        self.touched = true;
        self.target.erase(image.base, len).map_err(|why| {
            FlashError::Refused(format!(
                "erasing {len} bytes of flash from {:#x} over {}: {why}\n\n{HALF_WRITTEN}",
                image.base,
                self.target.describe()
            ))
        })
    }

    fn program(&mut self, image: &Image<'_>) -> Result<(), FlashError> {
        self.target.program(image.base, image.bytes).map_err(|why| {
            FlashError::Refused(format!(
                "programming the flash from {:#x} over {}: {why}\n\n{HALF_WRITTEN}",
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
        self.start().map_err(|why| {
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
/// reaches, as [`jtag_route_facts`] gives it. Returns the chip, its MAC address and its revision.
///
/// # Errors
/// The first step that failed, worded for a reader; several controllers and none named are refused,
/// each named.
pub fn open_usb_jtag(
    requested: Option<&str>,
    chip: &'static EspChip,
    flash: JtagFlash,
) -> Result<(UsbJtagChip, Mac, (u8, u8)), String> {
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
    Ok((UsbJtagChip { target, chip, flash, serial: identity.mac_string() }, mac, identity.revision))
}

#[cfg(test)]
mod tests;
