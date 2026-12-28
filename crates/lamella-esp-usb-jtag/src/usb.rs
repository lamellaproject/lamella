//! The USB link: the JTAG interface of an attached USB-Serial-JTAG controller, through
//! [`lamella_usbbulk`], chosen by the probe selection ladder; and [`open_chip`], which reaches the chip
//! behind it and names it.

use crate::chip::{CHIPS, ChipIdentity, EspChip, chip_by_chain_in, read_identity};
use crate::{
    ESPRESSIF_VID, EspUsbJtag, JTAG_INTERFACE_CLASS, JTAG_INTERFACE_PROTOCOL, JTAG_INTERFACE_SUBCLASS, Link,
    LinkError, USB_SERIAL_JTAG_PID,
};
use core::fmt;
use core::time::Duration;
use lamella_esp_chip::RevisionNotDescribed;
use lamella_jtag::chain::{ChainEntry, check_ir_lengths, read_idcodes};
use lamella_jtag::{ChainPosition, JtagAdapter, JtagError, Tap};
use lamella_probe_core::selection::{Candidate, Selection, Selector, choose};
use lamella_probe_core::{ProbeError, TargetAccess};
use lamella_riscv_debug::{DmError, JtagDtm, RiscvTarget};
use lamella_usbbulk::{ControlInterface, ControlRequest, InterfaceClass, InterfaceInfo, Recipient, RequestKind};

/// The JTAG interface's class, subclass and protocol, as [`lamella_usbbulk`] names an interface.
pub const JTAG_INTERFACE: InterfaceClass = InterfaceClass {
    class: JTAG_INTERFACE_CLASS,
    subclass: JTAG_INTERFACE_SUBCLASS,
    protocol: JTAG_INTERFACE_PROTOCOL,
};

/// How long one transfer or control request may take before it is a failure.
const TIMEOUT: Duration = Duration::from_millis(1000);

/// Why a USB-Serial-JTAG controller could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// The USB layer failed.
    Usb(lamella_usbbulk::Error),
    /// No attached controller matched.
    NotFound,
    /// Several controllers are attached and none was named; carries each one's serial number, the
    /// chip's MAC address, so one can be named.
    Ambiguous(Vec<String>),
    /// The one controller attached reports no serial number, so it cannot be opened by name.
    Unnamed,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Usb(error) => write!(f, "{error}"),
            OpenError::NotFound => f.write_str("no matching Espressif USB-Serial-JTAG controller is attached"),
            OpenError::Ambiguous(serials) => write!(
                f,
                "{} Espressif USB-Serial-JTAG controllers are attached ({}); name one by its serial number, \
                 the chip's MAC address",
                serials.len(),
                serials.join(", ")
            ),
            OpenError::Unnamed => {
                f.write_str("the attached Espressif USB-Serial-JTAG controller reports no serial number")
            }
        }
    }
}

impl std::error::Error for OpenError {}

/// Lists the attached USB-Serial-JTAG controllers' JTAG interfaces. Listing opens nothing.
///
/// # Errors
/// [`OpenError::Usb`] when the operating system could not be asked.
pub fn attached() -> Result<Vec<InterfaceInfo>, OpenError> {
    Ok(lamella_usbbulk::enumerate_class(JTAG_INTERFACE)
        .map_err(OpenError::Usb)?
        .into_iter()
        .filter(|info| (info.vendor_id, info.product_id) == (ESPRESSIF_VID, USB_SERIAL_JTAG_PID))
        .collect())
}

/// The JTAG interface of one attached USB-Serial-JTAG controller.
pub struct UsbLink {
    interface: ControlInterface,
    serial: String,
}

impl UsbLink {
    /// Opens the JTAG interface of the controller the selection ladder names: the one whose serial
    /// number is `requested`, else the one `LAMELLA_PROBE_SERIAL` names, else the only one attached.
    /// Several attached with none named is refused, and each is named in the refusal.
    ///
    /// # Errors
    /// [`OpenError`] when the ladder named no single controller, or the USB layer could not open it.
    pub fn open(requested: Option<&str>) -> Result<Self, OpenError> {
        let candidates: Vec<Candidate> = attached()?
            .into_iter()
            .map(|info| Candidate { vendor_id: info.vendor_id, product_id: info.product_id, serial: info.serial_number })
            .collect();
        let selector = Selector::named_or_environment(requested).with_vid_pid(ESPRESSIF_VID, USB_SERIAL_JTAG_PID);
        let serial = match choose(&candidates, &selector) {
            Selection::Unique(Some(serial)) => serial,
            Selection::Unique(None) => return Err(OpenError::Unnamed),
            Selection::NotFound => return Err(OpenError::NotFound),
            Selection::Ambiguous(serials) => return Err(OpenError::Ambiguous(serials)),
        };
        let interface = ControlInterface::open(ESPRESSIF_VID, USB_SERIAL_JTAG_PID, Some(&serial), JTAG_INTERFACE)
            .map_err(OpenError::Usb)?;
        Ok(Self { interface, serial })
    }

    /// The opened controller's serial number: the chip's MAC address.
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// A vendor request to the device, `wIndex` the JTAG interface's number (Table 32.3-4).
    fn vendor_request(&self, request: u8, value: u16) -> ControlRequest {
        ControlRequest {
            kind: RequestKind::Vendor,
            recipient: Recipient::Device,
            request,
            value,
            index: u16::from(self.interface.interface_number()),
        }
    }
}

fn link_error(error: lamella_usbbulk::Error) -> LinkError {
    LinkError(error.to_string())
}

impl Link for UsbLink {
    fn write_commands(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        self.interface.write_bulk(bytes, TIMEOUT).map_err(link_error)
    }

    fn read_captures(&mut self, buffer: &mut [u8]) -> Result<usize, LinkError> {
        self.interface.read_bulk(buffer, TIMEOUT).map_err(link_error)
    }

    fn vendor_out(&mut self, request: u8, value: u16) -> Result<(), LinkError> {
        let request = self.vendor_request(request, value);
        self.interface.control_out(request, &[], TIMEOUT).map_err(link_error)
    }

    fn vendor_in(&mut self, request: u8, value: u16, buffer: &mut [u8]) -> Result<usize, LinkError> {
        let request = self.vendor_request(request, value);
        self.interface.control_in(request, buffer, TIMEOUT).map_err(link_error)
    }

    fn get_descriptor(&mut self, value: u16, buffer: &mut [u8]) -> Result<usize, LinkError> {
        let request =
            ControlRequest { kind: RequestKind::Standard, recipient: Recipient::Device, request: 6, value, index: 0 };
        self.interface.control_in(request, buffer, TIMEOUT).map_err(link_error)
    }
}

/// The Debug Module of the chip behind an attached controller, reached through the controller's JTAG
/// interface: what [`open_chip`] opens.
pub type UsbTarget = RiscvTarget<JtagDtm<EspUsbJtag<UsbLink>>>;

/// Why the chip behind a controller could not be reached and named.
#[derive(Debug)]
pub enum ReachError {
    /// The controller could not be opened.
    Open(OpenError),
    /// The JTAG chain behind the controller could not be scanned.
    Chain(JtagError),
    /// No chip this crate names has the chain; carries what the chain reads, nearest TDO first.
    UnknownChain(Vec<ChainEntry>),
    /// The chain's IDCODEs are a chip's, but its instruction registers do not fit the chip's row.
    ChainMismatch {
        /// The chip the IDCODEs name.
        chip: &'static str,
        /// What the check of the row's lengths against the chain found.
        error: JtagError,
    },
    /// The chip's Debug Module could not be brought up.
    Connect(ProbeError),
    /// The chip's identity eFuses could not be read.
    Identity(DmError),
    /// The chip is of a revision that its row of the chip table does not describe.
    Revision(RevisionNotDescribed),
    /// The MAC address the chip's eFuses hold is not the controller's USB serial number.
    NotTheController {
        /// The controller's USB serial number.
        serial: String,
        /// The MAC address the eFuses hold, in the serial number's form.
        mac: String,
    },
}

impl fmt::Display for ReachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReachError::Open(error) => write!(f, "{error}"),
            ReachError::Chain(error) => write!(f, "the JTAG chain behind the controller could not be read: {error}"),
            ReachError::UnknownChain(entries) => {
                let read: Vec<String> = entries
                    .iter()
                    .map(|entry| match entry {
                        ChainEntry::Idcode(idcode) => format!("IDCODE {:#010x}", idcode.0),
                        ChainEntry::Bypass => String::from("a TAP with no IDCODE"),
                    })
                    .collect();
                write!(
                    f,
                    "no chip this crate names has the JTAG chain behind the controller, which reads, nearest TDO \
                     first: {}",
                    read.join(", ")
                )
            }
            ReachError::ChainMismatch { chip, error } => write!(
                f,
                "the JTAG chain behind the controller reads as an {chip}'s, but its instruction registers do not \
                 fit the {chip}'s: {error}"
            ),
            ReachError::Connect(error) => write!(f, "the chip's Debug Module could not be brought up: {error}"),
            ReachError::Identity(error) => write!(f, "the chip's identity eFuses could not be read: {error}"),
            ReachError::Revision(error) => write!(f, "{error}"),
            ReachError::NotTheController { serial, mac } => write!(
                f,
                "the chip's eFuses hold the MAC address {mac}, and the controller's USB serial number is {serial}"
            ),
        }
    }
}

impl std::error::Error for ReachError {}

/// Finds, among `chips`, the chip whose JTAG chain `tap` reaches, and where its harts' Debug Module
/// is: the chain's IDCODEs read from reset, the row whose whole chain they are
/// ([`chip_by_chain_in`]), the row's instruction register lengths checked against what the chain
/// itself captures ([`check_ir_lengths`]), and the position of the row's
/// [`debug_tap`](EspChip::debug_tap) in the chain. Every TAP is left in reset, and `tap` where it was.
///
/// # Errors
/// [`ReachError::Chain`] where the chain cannot be scanned, [`ReachError::UnknownChain`] for a chain
/// no row has, and [`ReachError::ChainMismatch`] where its instruction registers do not fit the
/// row's lengths.
pub fn place_chip<'a, A: JtagAdapter>(
    tap: &mut Tap<A>,
    chips: &'a [EspChip],
) -> Result<(&'a EspChip, ChainPosition), ReachError> {
    let entries = read_idcodes(tap).map_err(ReachError::Chain)?;
    let idcodes: Option<Vec<u32>> = entries
        .iter()
        .map(|entry| match entry {
            ChainEntry::Idcode(idcode) => Some(idcode.0),
            ChainEntry::Bypass => None,
        })
        .collect();
    let Some(chip) = idcodes.and_then(|idcodes| chip_by_chain_in(chips, &idcodes)) else {
        return Err(ReachError::UnknownChain(entries));
    };
    let lengths: Vec<usize> = chip.chain.iter().map(|tap| usize::from(tap.ir_len)).collect();
    let mismatch = |error| ReachError::ChainMismatch { chip: chip.name, error };
    check_ir_lengths(tap, &lengths).map_err(mismatch)?;
    let position = ChainPosition::in_chain(usize::from(chip.debug_tap), &lengths).ok_or_else(|| {
        mismatch(JtagError::Chain(format!("its row names TAP {} of a chain of {}", chip.debug_tap, lengths.len())))
    })?;
    Ok((chip, position))
}

/// Checks `identity`, read from the chip behind the controller whose USB serial number is `serial`,
/// before the chip is used: the MAC address its eFuses hold is that serial number, so it is the chip
/// behind that controller, and its row of the chip table describes the revision it has.
///
/// # Errors
/// [`ReachError::NotTheController`] and [`ReachError::Revision`].
pub fn check_identity(identity: &ChipIdentity, serial: &str) -> Result<(), ReachError> {
    if !identity.matches_serial(serial) {
        return Err(ReachError::NotTheController { serial: serial.to_owned(), mac: identity.mac_string() });
    }
    identity.chip.describes(identity.revision).map_err(ReachError::Revision)
}

/// Opens the controller [`UsbLink::open`] chooses for `requested` and reaches the chip behind it: the
/// chain read and placed ([`place_chip`]), the Debug Module brought up through the row's debugged
/// TAP with the chain's other TAPs in BYPASS, and the identity eFuses read, with the hart left
/// running, and checked ([`check_identity`]).
///
/// # Errors
/// [`ReachError`], for the first step that failed.
pub fn open_chip(requested: Option<&str>) -> Result<(UsbTarget, ChipIdentity), ReachError> {
    let link = UsbLink::open(requested).map_err(ReachError::Open)?;
    let serial = link.serial().to_owned();
    let mut tap = Tap::new(EspUsbJtag::new(link));
    let (chip, position) = place_chip(&mut tap, CHIPS)?;
    tap.set_position(position);
    let ir_len = usize::from(chip.chain[usize::from(chip.debug_tap)].ir_len);
    let mut target = RiscvTarget::new(JtagDtm::new(tap, ir_len));
    target.connect().map_err(ReachError::Connect)?;
    let identity = read_identity(target.dm(), chip).map_err(ReachError::Identity)?;
    check_identity(&identity, &serial)?;
    Ok((target, identity))
}
