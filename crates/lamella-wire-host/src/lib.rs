//! The HOST side of the Lamella Link debug + REPL channel:

pub use lamella_runner::{
    ArtifactLoad, OutputChunk, RunCollector, RunResult, baked_image_checksum, debug, deploy, exec,
    load, repl, run_program, send_image, send_program, serve_one, serve_one_with, stop_exit,
};

pub mod engine;
pub mod firmware;
pub mod identity;
#[cfg(any(feature = "repl-host", feature = "baked"))]
pub mod refusal;
pub mod terminal;
#[cfg(feature = "boards")]
pub mod boards;
#[cfg(feature = "baked")]
pub mod bake;
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub mod on_device;
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub mod reopen;
#[cfg(all(feature = "baked", any(test, feature = "loopback-board")))]
pub mod loopback;

#[cfg(feature = "debug-backend")]
pub mod debug_backend;

use lamella_wire::{Transport, TransportError};
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
use lamella_wire::{Frame, FrameReader, encode_frame};
#[cfg(feature = "tcp")]
use std::io::{Read, Write};
#[cfg(feature = "tcp")]
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// A [`Transport`] over a serial carrier (USB-CDC or UART). Frames are byte-framed via lamella-wire's
/// [`encode_frame`] / [`FrameReader`]; `poll` is non-blocking (a short read timeout).
#[cfg(feature = "serial")]
pub struct SerialTransport {
    port: Box<dyn SerialLine>,
    reader: FrameReader,
}

/// How long [`SerialTransport::poll`] waits for the line when it holds no whole frame.
#[cfg(feature = "serial")]
const POLL_READ: Duration = Duration::from_millis(50);

/// What the serial carrier needs of a line: a read bounded in time, and a write of a whole frame.
///
/// The operating system's port is one, and [`SerialTransport::open`] uses it; a test supplies its own
/// through [`SerialTransport::from_port`] to measure what the carrier asks of the line.
#[cfg(feature = "serial")]
pub trait SerialLine: Send {
    /// Reads whatever has arrived, waiting up to `timeout` for the first byte. Zero is the bound
    /// elapsing with nothing on the line.
    ///
    /// # Errors
    /// The port's own error when the read fails.
    fn read(&mut self, buffer: &mut [u8], timeout: Duration) -> Result<usize, lamella_serial_port::Error>;

    /// Writes every byte of `bytes`.
    ///
    /// # Errors
    /// The port's own error when the write fails or stalls.
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), lamella_serial_port::Error>;
}

#[cfg(feature = "serial")]
impl SerialLine for lamella_serial_port::Port {
    fn read(&mut self, buffer: &mut [u8], timeout: Duration) -> Result<usize, lamella_serial_port::Error> {
        lamella_serial_port::Port::read(self, buffer, Some(timeout))
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), lamella_serial_port::Error> {
        lamella_serial_port::Port::write_all(self, bytes)
    }
}

/// The two modem control lines a host sets on a serial port.
///
/// The operating system's port is one; a test supplies its own to see every state the lines pass
/// through, since a board that resets on them answers to those states, not to the last one alone.
#[cfg(feature = "serial")]
pub trait ControlLines {
    /// Asserts or clears DTR.
    ///
    /// # Errors
    /// The port's own error when the line cannot be changed.
    fn set_dtr(&mut self, on: bool) -> Result<(), lamella_serial_port::Error>;

    /// Asserts or clears RTS.
    ///
    /// # Errors
    /// The port's own error when the line cannot be changed.
    fn set_rts(&mut self, on: bool) -> Result<(), lamella_serial_port::Error>;
}

#[cfg(feature = "serial")]
impl ControlLines for lamella_serial_port::Port {
    fn set_dtr(&mut self, on: bool) -> Result<(), lamella_serial_port::Error> {
        lamella_serial_port::Port::set_dtr(self, on)
    }

    fn set_rts(&mut self, on: bool) -> Result<(), lamella_serial_port::Error> {
        lamella_serial_port::Port::set_rts(self, on)
    }
}

/// Clears DTR and RTS on a port just opened, for a board that resets on them: RTS first.
///
/// **THE ORDER IS THE POINT.** An Espressif chip's own USB-Serial-JTAG controller resets the chip
/// while RTS is asserted and DTR is clear, and takes both asserted as no action (ESP32-C6 Technical
/// Reference Manual, Table 32.3-2). Linux and macOS assert both lines as a port opens, before a
/// program can clear them. From there, clearing DTR first would reset the chip, and a program
/// running on it would be lost. Clearing RTS first passes through DTR asserted alone, which only sets
/// the chip's download flag, and both clear then clears it again, so the chip is never reset. On
/// Windows a port opens with both lines clear, and the clears change nothing.
#[cfg(feature = "serial")]
pub fn clear_control_lines(port: &mut dyn ControlLines) {
    port.set_rts(false).ok();
    port.set_dtr(false).ok();
}

/// Show everything that arrives on the carrier when `LAMELLA_WIRE_TRACE` is set.
///
/// # Why this is worth a function
///
/// **A target's firmware writes its diagnostics to the same line the protocol runs on**, and the frame
/// reader necessarily DISCARDS anything outside a frame -- resynchronizing is normal operation on a line
/// that also carries boot chatter. So a board that aborts, prints exactly why, and then fails to recover
/// looks to every host tool like a board that said nothing at all: **the explanation was transmitted and
/// thrown away one layer below the code that needed it.**
///
/// That is not a defect in the frame reader; it is the cost of sharing the line. The remedy is to make
/// the discarded bytes visible on request, which is all this does.
///
/// Non-printable bytes become `.` rather than being escaped, because the thing being hunted is a
/// sentence -- a hex dump of a frame with a sentence buried in it is harder to read than the sentence
/// with the frame bytes flattened.
#[cfg(feature = "serial")]
fn trace_received(bytes: &[u8]) {
    if std::env::var_os("LAMELLA_WIRE_TRACE").is_none() {
        return;
    }
    let rendered: String = bytes
        .iter()
        .map(|&byte| match byte {
            b'\r' | b'\n' | 0x20..=0x7E => char::from(byte),
            _ => '.',
        })
        .collect();
    eprint!("{rendered}");
}

/// Why a `usb-serial:<id>` target could not be turned into a port name.
///
/// States with different remedies, so they are variants rather than one failure: "plug the board
/// in / check the serial" against "say which of these you meant", and a machine whose ports could
/// not be listed at all, which is neither. It lives HERE, in the host
/// crate, and deliberately not in [`TransportError`] -- that type is shared with `no_std` firmware,
/// where a payload-carrying enum variant measures ~1,950 bytes of flash for a
/// condition no device can ever be in.
#[cfg(feature = "serial")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// No attached USB-backed port reports a serial containing the requested text.
    NoSuchSerial(String),
    /// More than one does. Carries every match, because the useful message names the alternatives.
    Ambiguous(String, Vec<String>),
    /// The attached ports could not be listed, so no serial was looked for. Read as "no such
    /// serial", it would send the user to check a board that may be plugged in.
    List(lamella_serial_port::Error),
}

#[cfg(feature = "serial")]
impl core::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoSuchSerial(wanted) => write!(
                f,
                "no attached port carries a USB serial containing {wanted:?} -- run `wire-boards` to list them"
            ),
            Self::Ambiguous(wanted, ports) => write!(
                f,
                "{:?} matches {} attached boards ({}) -- give more of the serial",
                wanted,
                ports.len(),
                ports.join(", ")
            ),
            Self::List(error) => write!(f, "{error}"),
        }
    }
}

/// Turn a target string into a port name: `usb-serial:<id>` resolves through the attached boards' USB
/// serial numbers, anything else is already a port name and is returned unchanged.
///
/// # Why a serial is the addressable form and a port name is not
///
/// **A COM number is an assignment, not an identity.** The OS hands it out, it changes when a board
/// moves to a different hub port, and on a shared bench two people can be handed each other's. Every
/// other carrier in this tree already refuses to work that way -- `st-enumerate` lists probes by
/// descriptor serial, `wire-list` lists native-USB boards by serial, and `stlink-flash` REQUIRES one
/// because a flash tool that picks its own probe can erase somebody else's board. The serial carrier
/// was the last one that could only be named as `COM64`, and it is the one most boards use: every
/// micro:bit, every ST board reached through its on-board debugger's virtual COM port.
///
/// The mapping was never missing from the machine, only from us -- a USB-CDC port's parent device is
/// the board or probe itself, and its `iSerialNumber` is exactly what `st-enumerate` prints.
///
/// **Ambiguity is REFUSED, not resolved by picking the first.** A substring match is a convenience
/// for a human reading a serial off a label; silently taking one of several matches is how a tool
/// writes to the wrong board, and probe serials commonly share a prefix.
///
/// # Errors
/// [`ResolveError`] if nothing matches, if more than one does, or if the attached ports cannot be
/// listed.
#[cfg(feature = "serial")]
pub fn resolve_target(target: &str) -> Result<String, ResolveError> {
    let Some(wanted) = target.strip_prefix("usb-serial:") else {
        return Ok(target.to_string());
    };
    let needle = wanted.to_ascii_lowercase();
    let matches: Vec<String> = lamella_serial_port::list()
        .map_err(ResolveError::List)?
        .into_iter()
        .filter(|port| {
            port.usb
                .as_ref()
                .and_then(|usb| usb.serial_number.as_deref())
                .is_some_and(|actual| actual.to_ascii_lowercase().contains(&needle))
        })
        .map(|port| port.name)
        .collect();
    match matches.len() {
        0 => Err(ResolveError::NoSuchSerial(wanted.to_string())),
        1 => Ok(matches.into_iter().next().expect("length checked")),
        _ => Err(ResolveError::Ambiguous(wanted.to_string(), matches)),
    }
}

#[cfg(feature = "serial")]
impl SerialTransport {
    /// Open the serial carrier at `path` -- either a port name (`"COM5"` / `"/dev/ttyACM0"`) or
    /// `usb-serial:<id>`, which selects the board by its USB serial number (see [`resolve_target`]).
    /// The baud is moot for native USB-CDC but honored for a real UART.
    ///
    /// A board that resets on DTR or RTS -- an Espressif USB-Serial-JTAG, an Arduino Due's
    /// programming port -- has both lines held clear, which on Windows means opening it does not
    /// reset it. On Linux and macOS the operating system asserts both lines as the port opens,
    /// before they can be cleared, so there the open can reset a board that resets on that edge, as
    /// the Due's programming port does. The clearing itself never resets an Espressif chip
    /// ([`clear_control_lines`]).
    ///
    /// # Errors
    /// [`TransportError::Carrier`] if the port cannot be opened, if a `usb-serial:` target names no
    /// board or more than one, or if the attached ports cannot be listed, which the open needs to
    /// tell whether the board resets on DTR or RTS. Call [`resolve_target`] first when the caller
    /// wants to tell a user WHICH of those happened -- this signature is shared with the
    /// carrier-neutral driver and cannot widen without reaching the `no_std` side.
    pub fn open(target: &str, baud: u32) -> Result<Self, TransportError> {
        let resolved = resolve_target(target).map_err(|_| TransportError::Carrier)?;
        let path = resolved.as_str();
        let resets_on_dtr = lamella_serial_port::list()
            .map_err(|_| TransportError::Carrier)?
            .into_iter()
            .find(|port| port.is_opened_by(path))
            .and_then(|port| port.usb)
            .is_some_and(|usb| {
                usb.vendor_id == 0x303a || (usb.vendor_id == 0x2341 && usb.product_id == 0x003D)
            });
        let mut port = lamella_serial_port::Port::open(path, &lamella_serial_port::Settings::new(baud))
            .map_err(|_| TransportError::Carrier)?;
        if resets_on_dtr {
            clear_control_lines(&mut port);
        } else {
            port.set_dtr(true).map_err(|_| TransportError::Carrier)?;
            port.set_rts(true).ok();
        }
        std::thread::sleep(Duration::from_millis(300));
        Ok(Self::from_port(Box::new(port)))
    }

    /// Wrap a line the caller already has.
    ///
    /// Exists so the frame-delivery order above can be measured against a line that records what
    /// it was asked to do. That order is a latency property, invisible to any test that reads what
    /// arrived without also counting how many times the carrier was consulted to get it.
    pub fn from_port(port: Box<dyn SerialLine>) -> Self {
        Self { port, reader: FrameReader::new() }
    }
}

#[cfg(feature = "serial")]
impl Transport for SerialTransport {
    fn send(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), TransportError> {
        let frame = encode_frame(msg_type, seq, payload).ok_or(TransportError::PayloadTooLarge)?;
        self.port.write_all(&frame).map_err(|_| TransportError::Carrier)
    }

    fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
        if let Some(frame) = self.reader.next_frame() {
            return Ok(Some(frame));
        }
        let mut buf = [0u8; 512];
        match self.port.read(&mut buf, POLL_READ) {
            Ok(0) => {}
            Ok(n) => {
                trace_received(&buf[..n]);
                self.reader.push(&buf[..n]);
            }
            Err(_) => return Err(TransportError::Carrier),
        }
        Ok(self.reader.next_frame())
    }

    fn discarded_bytes(&self) -> Option<u64> {
        Some(self.reader.discarded_bytes())
    }
}

/// A [`Transport`] over the native USB (driverless WinUSB) Lamella Link carrier -- the device's vendor
/// interface bulk pipes carry the same [`encode_frame`] framing a UART carrier uses. `send` writes an
/// encoded frame (the OS splits it across the bulk max packet); `poll` reads a bulk packet with a short
/// timeout and feeds a [`FrameReader`], so the self-synchronizing framing reassembles across packets.
#[cfg(feature = "usb")]
pub struct UsbTransport {
    device: lamella_usbbulk::Device,
    reader: FrameReader,
}

#[cfg(feature = "usb")]
impl UsbTransport {
    /// Open the Lamella Link vendor interface -- its VID/PID + WinUSB interface GUID from
    /// [`lamella_wire::usb`].
    ///
    /// # Errors
    /// [`TransportError::Carrier`] if no matching device is present or it cannot be opened.
    pub fn open() -> Result<Self, OpenFailure> {
        Self::open_ids(lamella_wire::usb::VID, lamella_wire::usb::PID)
    }

    /// Open a specific `vid`/`pid` on the Lamella Link interface GUID (a board built with its own id pair).
    ///
    /// # Errors
    /// As [`Self::open_matching`].
    pub fn open_ids(vid: u16, pid: u16) -> Result<Self, OpenFailure> {
        Self::open_matching(vid, pid, None)
    }

    /// Open the Lamella Link board matching `vid`/`pid` AND -- when several boards share the id
    /// pair -- a case-insensitive substring of its USB serial number (an RP2350 reports its
    /// 16-hex-digit chip id; what a board reports is its firmware's choice). `None` opens the
    /// first match.
    ///
    /// # Errors
    /// [`TransportError::Carrier`] if no matching device is present or it cannot be opened, with what the
    /// OS said of the second.
    pub fn open_matching(vid: u16, pid: u16, serial: Option<&str>) -> Result<Self, OpenFailure> {
        let device = lamella_usbbulk::Device::open_interface(
            lamella_wire::usb::WINUSB_INTERFACE_GUID,
            vid,
            pid,
            serial,
        )
        .map_err(usb_open_failure)?;
        Ok(Self { device, reader: FrameReader::new() })
    }

    /// List the attached Lamella Link boards, with product + serial strings where the OS reports
    /// them -- the picker's data source.
    ///
    /// On Windows it is every device publishing the Lamella Link interface GUID, under any vendor and
    /// product id -- a board built with its own id pair, which [`Self::open_ids`] opens, included.
    /// Elsewhere there is no interface-GUID registry, so it is every attached vendor-bulk device that
    /// [`lamella_wire::usb::is_link`] accepts.
    ///
    /// # Errors
    /// [`TransportError::Carrier`] if the interface-GUID scan fails outright, or the generic
    /// enumeration that stands in for it does.
    pub fn list() -> Result<Vec<lamella_usbbulk::DeviceInfo>, TransportError> {
        match lamella_usbbulk::enumerate_interface(lamella_wire::usb::WINUSB_INTERFACE_GUID) {
            Ok(boards) => Ok(boards),
            Err(lamella_usbbulk::Error::Unsupported) => Ok(lamella_usbbulk::enumerate()
                .map_err(|_| TransportError::Carrier)?
                .into_iter()
                .filter(|board| lamella_wire::usb::is_link(board.vendor_id, board.product_id))
                .collect()),
            Err(_) => Err(TransportError::Carrier),
        }
    }
}

/// A serial port the OS reports, with its USB identity when it is a USB device -- the serial half of the
/// board picker (an RPi Debug Probe / FTDI / EDBG UART, etc.).
#[cfg(feature = "serial")]
#[derive(Debug, Clone)]
pub struct SerialPortDesc {
    /// The OS port name (`COM8`, `/dev/ttyACM0`, `/dev/cu.usbmodemXXXX`, ...).
    pub port: String,
    /// USB vendor id, when the port is a USB device.
    pub vid: Option<u16>,
    /// USB product id, when the port is a USB device.
    pub pid: Option<u16>,
    /// USB serial-number string, if the OS reported one.
    pub serial_number: Option<String>,
    /// USB product string, if the OS reported one.
    pub product: Option<String>,
}

/// List the OS serial ports (cross-platform: Windows / macOS / Linux), with USB identity where the port is a
/// USB device -- the serial half of the board picker. A bare (non-USB) UART comes back with `vid`/`pid` `None`.
/// A machine whose ports cannot be listed lists none.
#[cfg(feature = "serial")]
#[must_use]
pub fn list_serial() -> Vec<SerialPortDesc> {
    lamella_serial_port::list()
        .unwrap_or_default()
        .into_iter()
        .map(|port| {
            let (vid, pid, serial_number, product) = match port.usb {
                Some(usb) => {
                    (Some(usb.vendor_id), Some(usb.product_id), usb.serial_number, usb.product)
                }
                None => (None, None, None, None),
            };
            SerialPortDesc { port: port.name, vid, pid, serial_number, product }
        })
        .collect()
}

/// The board a Lamella Link's USB product string names, which is known with nothing opened:
/// `Raspberry Pi Pico 2 W` from `Lamella Link (Raspberry Pi Pico 2 W)`, a note on the build included.
///
/// **NO BOARD IS LISTED,** so a board newer than this tool is named by it, and a host learns which board
/// it is talking to from the board's HELLO either way. What identifies a device stays its USB ids and serial.
#[must_use]
pub fn board_named_by_link(product: &str) -> Option<&str> {
    let name = product.strip_prefix("Lamella Link (")?.strip_suffix(')')?.trim();
    (!name.is_empty()).then_some(name)
}

/// What a refusal reason MEANS, as a sentence somebody can act on.
///
/// A refusal is the target answering, not failing, and each reason has a different remedy: one says
/// stop asking, the other says wait for a colleague to unplug. Rendering the struct printed
/// `reason: 2, msg_type: 2` for the second, which reads as a protocol fault and sends the reader to
/// the cable -- the one direction that cannot help.
#[must_use]
pub fn describe_refusal(reason: u8) -> String {
    match reason {
        lamella_wire::error::SESSION_HELD => String::from(concat!(
            "another connection already holds the board's debug session -- typically someone at ",
            "the board with a cable, or a computer that did not let go of it. Try again once it ",
            "lets go; resetting the board ends a session whose computer is gone.",
        )),
        lamella_wire::error::UNKNOWN_MESSAGE_TYPE => String::from(concat!(
            "the board's firmware does not support this request, and asking again will not ",
            "change that: only firmware that supports it will.",
        )),
        other => format!("for a reason (code {other}) this version of Lamella cannot describe"),
    }
}

/// What failed on a link to a board, in words, for the middle of a sentence that names the board. **No
/// reader is shown the error's type,** which names nothing they can act on.
#[must_use]
pub fn link_failure(error: TransportError) -> String {
    match error {
        TransportError::Closed => "nothing came back in time, or the connection closed".to_owned(),
        TransportError::Stalled => "it stopped taking data".to_owned(),
        TransportError::PayloadTooLarge => "the message is too long for one frame on this link".to_owned(),
        TransportError::Refused { reason, .. } => describe_refusal(reason),
        TransportError::MalformedReply { .. } => {
            "it answered in a form this version of Lamella cannot read".to_owned()
        }
        TransportError::VersionMismatch { target_min, target_max } => {
            version_mismatch(lamella_wire::PROTOCOL_VERSION, target_min, target_max)
        }
        _ => "the connection to it failed".to_owned(),
    }
}

/// Whether `target` names a board by Lamella Link's own USB identity. Only Lamella's firmware
/// enumerates as one, so a board reached that way has firmware, and its silence is not a missing one.
#[must_use]
pub fn has_link_identity(target: &str) -> bool {
    classify_target(target) == TargetKind::Usb && {
        let (vid, pid, _) = parse_usb_target(target);
        (vid, pid) == (lamella_wire::usb::VID, lamella_wire::usb::PID)
    }
}

/// Why a board on Lamella Link's own USB identity ([`has_link_identity`]) can be silent, for every host to
/// say the one way, after a colon or a dash.
pub const SILENT_WITH_FIRMWARE: &str = "its USB says it runs Lamella firmware, so it has firmware: a board \
    stops reading its USB while its program computes and neither prints nor sleeps, as Lamella's Python \
    firmware does, and answers once the program prints, sleeps or ends";

/// A link to a board that could not be opened: what the rest of the link reads it as, and the operating
/// system's own words where it gave some.
///
/// [`TransportError`] is shared with the firmware and holds no text, and what the OS said is the one thing
/// a person can act on: on Linux, with no udev rule, a board that is there refuses every user but root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFailure {
    /// What the link reads this as.
    pub error: TransportError,
    /// Why, as the OS put it. `None` when nothing more is known than `error`.
    pub why: Option<String>,
}

impl From<TransportError> for OpenFailure {
    fn from(error: TransportError) -> Self {
        OpenFailure { error, why: None }
    }
}

impl From<OpenFailure> for TransportError {
    fn from(failure: OpenFailure) -> Self {
        failure.error
    }
}

/// Why a link to a board could not be opened, in words, for the middle of a sentence that names the board.
/// What the OS said comes first, where it said anything.
#[must_use]
pub fn open_failure(failure: impl Into<OpenFailure>) -> String {
    let failure = failure.into();
    if let Some(why) = failure.why {
        return why.trim_end_matches('.').to_owned();
    }
    match failure.error {
        TransportError::Carrier => "it is not attached, or another program holds it".to_owned(),
        other => link_failure(other),
    }
}

/// A Link's open that failed: no device matching says nothing more than the link's own words do, and any
/// other failure keeps what the OS said, with [`lamella_probe_core::hint_after_a_refusal`]'s word after it.
#[cfg(feature = "usb")]
fn usb_open_failure(error: lamella_usbbulk::Error) -> OpenFailure {
    let why = match error {
        lamella_usbbulk::Error::NotFound => None,
        other => {
            let said = other.to_string();
            Some(format!("{}{}", said.trim_end_matches('.'), lamella_probe_core::hint_after_a_refusal(&said)))
        }
    };
    OpenFailure { error: TransportError::Carrier, why }
}

/// A device that opened and whose link then failed in the HELLO, which is not a device that would not open.
#[cfg(feature = "debug-backend")]
pub(crate) fn failed_after_the_open(error: TransportError) -> OpenFailure {
    OpenFailure { error, why: Some(format!("it opened, and then {}", link_failure(error))) }
}

/// A board that answered, and whose firmware offers no debugging.
#[cfg(feature = "debug-backend")]
pub(crate) fn cannot_debug() -> OpenFailure {
    OpenFailure { error: TransportError::Closed, why: Some("it answered, and its firmware offers no debugging".to_owned()) }
}

/// Parse an example's `usb` target argument into (vid, pid, serial-substring):
/// - `usb` -- the Lamella Link VID/PID, first attached board;
/// - `usb:<vid>:<pid>` -- hex id pair (each exactly 4 hex digits), e.g. `usb:39e9:0001`;
/// - `usb:<vid>:<pid>:<serial-number>` -- id pair plus a serial-substring pick;
/// - `usb:<serial-number>` -- the Lamella Link VID/PID, board picked by a case-insensitive serial
/// substring (chip-id serials are hex, so a single token is ALWAYS a serial -- overriding
/// the ids requires the full pair form).
///
/// It reads only the text, so every build has it, as every build has [`has_link_identity`], which
/// calls it.
pub fn parse_usb_target(target: &str) -> (u16, u16, Option<String>) {
    fn hex4(s: &str) -> Option<u16> {
        (s.len() == 4).then(|| u16::from_str_radix(s, 16).ok()).flatten()
    }
    let mut vid = lamella_wire::usb::VID;
    let mut pid = lamella_wire::usb::PID;
    let mut serial = None;
    let mut parts = target.splitn(4, ':').skip(1).filter(|s| !s.is_empty()).peekable();
    if let Some(first) = parts.next() {
        match (hex4(first), parts.peek().and_then(|s| hex4(s))) {
            (Some(v), Some(p)) => {
                vid = v;
                pid = p;
                parts.next();
                serial = parts.next().map(str::to_string);
            }
            _ => serial = Some(first.to_string()),
        }
    }
    (vid, pid, serial)
}

/// The target string that names `board` -- **what to hand [`open_target`] to reach this exact
/// device**, and the answer a listing should print.
///
/// **THE GRAMMAR IS NOT PART OF THIS PROMISE.** The contract is only that what comes out of here
/// goes back into [`open_target`] and reaches the same board; the spelling stays private to this
/// crate, so it can gain a field (a hub, a port) without moving every caller. A public
/// `format(vid, pid, serial)` would have promised the shape instead of the property.
///
/// It exists so the string has ONE writer. Spelled at each call site instead, a format with
/// several writers and one private reader cannot be round-trip tested by any of them -- and the
/// drift that ends with a listing showing a target nothing can open is silent until somebody
/// pastes one in.
#[cfg(feature = "usb")]
#[must_use]
pub fn usb_target_of(board: &lamella_usbbulk::DeviceInfo) -> String {
    format_usb_target(board.vendor_id, board.product_id, board.serial_number.as_deref())
}

/// The private spelling of a usb target, and the inverse of [`parse_usb_target`]: the full id-pair
/// form, so it round-trips whatever the ids are.
///
/// Not public: see [`usb_target_of`]. The four-digit padding is load-bearing -- a `{:x}` printer
/// turns `(0x39e9, 0x0001)` into `usb:39e9:1`, which parses back as the DEFAULT pid with the SERIAL
/// `39e9`, because a single token is always read as a serial. That is not an error anywhere; it is
/// a target that opens a different board.
#[cfg(feature = "usb")]
fn format_usb_target(vid: u16, pid: u16, serial: Option<&str>) -> String {
    match serial {
        Some(serial) => format!("usb:{vid:04x}:{pid:04x}:{serial}"),
        None => format!("usb:{vid:04x}:{pid:04x}"),
    }
}

#[cfg(feature = "usb")]
impl Transport for UsbTransport {
    fn send(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), TransportError> {
        let frame = encode_frame(msg_type, seq, payload).ok_or(TransportError::PayloadTooLarge)?;
        self.device.write_packet(&frame).map_err(bulk_write_failure)
    }

    fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
        if let Some(frame) = self.reader.next_frame() {
            return Ok(Some(frame));
        }
        let mut buf = [0u8; 512];
        let count = bulk_read_bytes(self.device.poll_packet(&mut buf, Duration::from_millis(50)))?;
        self.reader.push(&buf[..count]);
        Ok(self.reader.next_frame())
    }

    fn discarded_bytes(&self) -> Option<u64> {
        Some(self.reader.discarded_bytes())
    }
}

/// What a bulk write's failure is to a session: a write that timed out is a board that is there and
/// not reading its USB, and any other failure is one that has gone away.
#[cfg(feature = "usb")]
fn bulk_write_failure(error: lamella_usbbulk::Error) -> TransportError {
    match error {
        lamella_usbbulk::Error::Timeout => TransportError::Stalled,
        _ => TransportError::Carrier,
    }
}

/// How many bytes a bulk read delivered to a session, or why the session is over.
///
/// **A READ THAT TIMED OUT IS A BOARD WITH NOTHING TO SAY, AND ANY OTHER FAILURE ENDS THE SESSION.**
/// A running program can be silent for as long as it likes, so a quiet read must not end anything;
/// a board that has been unplugged must end it at once, instead of leaving the tool waiting on it. The
/// transfer stays outstanding across the timeout ([`lamella_usbbulk::Device::poll_packet`]), on every OS,
/// so nothing that arrives as it runs out is lost.
#[cfg(feature = "usb")]
fn bulk_read_bytes(read: lamella_usbbulk::Result<usize>) -> Result<usize, TransportError> {
    match read {
        Ok(count) => Ok(count),
        Err(lamella_usbbulk::Error::Timeout) => Ok(0),
        Err(_) => Err(TransportError::Carrier),
    }
}

/// A [`Transport`] over TCP -- the carrier for a board that is reached across a network rather
/// than down a cable.
///
/// Two arrangements use it and it does not distinguish them, because from here they are the same
/// socket: a board with its own network interface serving Lamella Link itself, and a board reached
/// through a relay daemon running on a companion processor beside it.
///
/// # What differs from the cable carriers
///
/// **Nagle's algorithm is turned OFF.** It exists to coalesce small writes into fuller segments,
/// and this protocol's traffic is exactly what it coalesces: short request frames whose replies
/// the sender is waiting on. Left on, it adds a round trip's delay to interactive stepping in
/// order to save bandwidth nobody here is short of.
///
/// **A write that does not finish ENDS the session.** A frame is length-prefixed, so half of one
/// on the wire is not a short frame -- it is a frame header promising bytes that will never come,
/// and the far side consumes whatever follows as its payload. Rather than continue on a stream
/// whose next frame boundary is a guess, the transport reports [`TransportError::Carrier`] and
/// stays ended. The remedy is a new connection, which is a new session, which is the honest thing
/// to make the caller do -- see [`TcpTransport::connect`].
///
/// **Ending the session does not stop the reading**, though, because the two directions of a
/// socket fail independently. A peer that replies and then stops reading breaks the next write
/// while its reply is still on its way in, and a transport that took a write failure as a reason
/// to stop reading would discard an answer it already had. What survives that is up to the
/// platform's socket layer; what this transport does with whatever survives is deliver it, and
/// report the failure once there is nothing left.
#[cfg(feature = "tcp")]
pub struct TcpTransport {
    stream: TcpStream,
    reader: FrameReader,
    /// Why this session ended, once it has. Frames in hand -- and frames still arriving -- are
    /// delivered afterward; see [`TcpTransport::poll`]. First ending wins.
    ended: Option<TransportError>,
    /// Whether the RECEIVE side has reached its end. Tracked apart from `ended` because the two
    /// directions of a socket fail independently: a peer that half-closes after replying breaks
    /// the next write while leaving its reply perfectly readable, and one flag cannot hold both
    /// facts without the write failure suppressing the read.
    read_ended: bool,
    write_timeout: Duration,
}

/// How long a poll waits for bytes before reporting that none arrived. Matches the serial and USB
/// carriers, so a driver's polling loop behaves the same whichever one is under it.
#[cfg(feature = "tcp")]
const TCP_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// Read size per poll. The frame reader reassembles across reads, so this bounds how much one poll
/// moves rather than how large a frame may be.
#[cfg(feature = "tcp")]
const TCP_READ_CHUNK: usize = 4096;

/// Parse a `tcp:` target into a `host:port` address string: `tcp:<host>`, `tcp:<host>:<port>`, or
/// a bare `<host>:<port>`. A target with no port gets [`lamella_wire::tcp::DEFAULT_PORT`].
///
/// An IPv6 literal is written in brackets (`tcp:[::1]:14825`), which is the notation every other
/// tool uses and the only one that can be told from a bare address whose colons are its own.
#[cfg(feature = "tcp")]
#[must_use]
pub fn parse_tcp_target(target: &str) -> String {
    let body = target.strip_prefix("tcp:").unwrap_or(target);
    let has_port = match body.rfind(']') {
        Some(close) => body[close + 1..].starts_with(':'),
        None => body.matches(':').count() == 1,
    };
    if has_port {
        body.to_string()
    } else {
        format!("{body}:{}", lamella_wire::tcp::DEFAULT_PORT)
    }
}

#[cfg(feature = "tcp")]
impl TcpTransport {
    /// Connect to a target and start a session on it.
    ///
    /// `target` is `tcp:<host>[:<port>]` or a bare `<host>:<port>` (see [`parse_tcp_target`]).
    /// A name resolving to several addresses is tried in the resolver's order, so a board reachable
    /// over both address families connects over whichever answers.
    ///
    /// # Errors
    /// [`TransportError::Carrier`] if the target does not resolve, or if no address accepted a
    /// connection within `timeout`.
    pub fn connect(target: &str, timeout: Duration) -> Result<Self, TransportError> {
        let address = parse_tcp_target(target);
        let candidates: Vec<SocketAddr> =
            address.to_socket_addrs().map_err(|_| TransportError::Carrier)?.collect();
        for candidate in candidates {
            if let Ok(stream) = TcpStream::connect_timeout(&candidate, timeout) {
                return Self::from_stream(stream);
            }
        }
        Err(TransportError::Carrier)
    }

    /// Start a session on a socket the caller already has.
    ///
    /// This is how the host LISTENS: a board that sits behind a router which will not forward a
    /// port to it dials out instead, and the host accepts the connection and hands the stream
    /// here. Nothing above the transport can tell which way the connection was established.
    ///
    /// # Errors
    /// [`TransportError::Carrier`] if the socket options cannot be set, which on a live connection
    /// means the connection is not live.
    pub fn from_stream(stream: TcpStream) -> Result<Self, TransportError> {
        stream.set_nodelay(true).map_err(|_| TransportError::Carrier)?;
        stream.set_read_timeout(Some(TCP_POLL_TIMEOUT)).map_err(|_| TransportError::Carrier)?;
        Ok(Self {
            stream,
            reader: FrameReader::new(),
            ended: None,
            read_ended: false,
            write_timeout: Duration::from_secs(10),
        })
    }

    /// Record why the session ended, keeping the FIRST reason. A write failure followed by the
    /// peer's clean close must report the failure: it is the one with a remedy attached.
    fn end(&mut self, why: TransportError) {
        if self.ended.is_none() {
            self.ended = Some(why);
        }
    }

    /// Set how long a single frame's write may take before the session is ended. The default is
    /// ten seconds, which is generous for the largest frame this wire carries on any link fast
    /// enough to be worth debugging over.
    pub fn set_write_timeout(&mut self, timeout: Duration) {
        self.write_timeout = timeout;
    }

    /// The address of the peer, for a tool that wants to report what it is talking to.
    ///
    /// # Errors
    /// [`TransportError::Carrier`] if the socket cannot report it.
    pub fn peer(&self) -> Result<SocketAddr, TransportError> {
        self.stream.peer_addr().map_err(|_| TransportError::Carrier)
    }

    /// Whether this session has ended. A closed session still yields frames that arrived before
    /// it closed.
    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.ended.is_some()
    }

    /// Write every byte or end the session, tracking progress so a stall is never mistaken for a
    /// completed write.
    fn write_whole_frame(&mut self, frame: &[u8]) -> Result<(), TransportError> {
        let deadline = Instant::now() + self.write_timeout;
        let mut at = 0;
        while at < frame.len() {
            match self.stream.write(&frame[at..]) {
                Ok(0) => break,
                Ok(count) => at += count,
                Err(ref error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            }
            if at < frame.len() && Instant::now() >= deadline {
                break;
            }
        }
        if at < frame.len() {
            self.end(TransportError::Carrier);
            return Err(TransportError::Carrier);
        }
        self.stream.flush().map_err(|_| {
            self.end(TransportError::Carrier);
            TransportError::Carrier
        })
    }
}

#[cfg(feature = "tcp")]
impl Transport for TcpTransport {
    fn send(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), TransportError> {
        if let Some(ended) = self.ended {
            return Err(ended);
        }
        let frame = encode_frame(msg_type, seq, payload).ok_or(TransportError::PayloadTooLarge)?;
        self.write_whole_frame(&frame)
    }

    fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
        if let Some(frame) = self.reader.next_frame() {
            return Ok(Some(frame));
        }
        if !self.read_ended {
            let mut buf = [0u8; TCP_READ_CHUNK];
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    self.read_ended = true;
                    self.end(TransportError::Closed);
                }
                Ok(count) => self.reader.push(&buf[..count]),
                Err(ref error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => {
                    self.read_ended = true;
                    self.end(TransportError::Carrier);
                }
            }
        }
        match (self.reader.next_frame(), self.ended) {
            (Some(frame), _) => Ok(Some(frame)),
            (None, Some(ended)) => Err(ended),
            (None, None) => Ok(None),
        }
    }

    fn discarded_bytes(&self) -> Option<u64> {
        Some(self.reader.discarded_bytes())
    }
}

/// Whichever carrier a target string named.
///
/// The tools are generic over [`Transport`], so they take this without knowing which arm they got.
/// It exists so that the mapping from a target string to a carrier lives in ONE place: before it
/// did, each tool carried its own copy of the dispatch, which is why a carrier could be added and
/// reach none of them. A new carrier now reaches every tool by being added here.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
#[non_exhaustive]
pub enum AnyTransport {
    /// A serial port, by name or by USB serial number.
    #[cfg(feature = "serial")]
    Serial(SerialTransport),
    /// The native-USB vendor interface.
    #[cfg(feature = "usb")]
    Usb(UsbTransport),
    /// A network socket, direct to a board or through a relay.
    #[cfg(feature = "tcp")]
    Tcp(TcpTransport),
}

#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
impl Transport for AnyTransport {
    fn send(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), TransportError> {
        match self {
            #[cfg(feature = "serial")]
            Self::Serial(carrier) => carrier.send(msg_type, seq, payload),
            #[cfg(feature = "usb")]
            Self::Usb(carrier) => carrier.send(msg_type, seq, payload),
            #[cfg(feature = "tcp")]
            Self::Tcp(carrier) => carrier.send(msg_type, seq, payload),
        }
    }

    fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
        match self {
            #[cfg(feature = "serial")]
            Self::Serial(carrier) => carrier.poll(),
            #[cfg(feature = "usb")]
            Self::Usb(carrier) => carrier.poll(),
            #[cfg(feature = "tcp")]
            Self::Tcp(carrier) => carrier.poll(),
        }
    }

    fn discarded_bytes(&self) -> Option<u64> {
        match self {
            #[cfg(feature = "serial")]
            Self::Serial(carrier) => carrier.discarded_bytes(),
            #[cfg(feature = "usb")]
            Self::Usb(carrier) => carrier.discarded_bytes(),
            #[cfg(feature = "tcp")]
            Self::Tcp(carrier) => carrier.discarded_bytes(),
        }
    }
}

/// Which carrier a target string names, decided WITHOUT opening anything.
///
/// Separated from opening so a tool can report an unbuildable target before it starts, and so the
/// syntax can be tested without hardware -- the rule is prefix-only and there is nothing about it
/// that needs a board to check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    /// `tcp:<host>[:<port>]`, or a bare `host:port`.
    Tcp,
    /// `usb`, `usb:<serial-number>`, or `usb:<vid>:<pid>[:<serial-number>]`.
    Usb,
    /// A port name, or `usb-serial:<usb-serial-substring>`.
    Serial,
}

/// Classify a target string.
///
/// A bare `host:port` reads as TCP, and that is the one rule a reader should check against their
/// own habits: a Windows port name (`COM8`) carries no colon and an appended one is not a thing
/// anybody writes, while `192.168.1.50:14825` is exactly what somebody types. A `/dev/...` path can
/// contain a colon on no platform this runs on. Where the guess would be wrong, `usb-serial:` says so
/// explicitly and always wins.
#[must_use]
pub fn classify_target(target: &str) -> TargetKind {
    if target.starts_with("tcp:") {
        return TargetKind::Tcp;
    }
    if target == "usb" || target.starts_with("usb:") {
        return TargetKind::Usb;
    }
    if target.starts_with("usb-serial:") {
        return TargetKind::Serial;
    }
    let looks_like_address = target.starts_with('[')
        || matches!(target.split_once(':'),
            Some((host, port)) if !host.is_empty()
                && !port.is_empty()
                && !port.contains(':')
                && port.bytes().all(|b| b.is_ascii_digit()));
    if looks_like_address { TargetKind::Tcp } else { TargetKind::Serial }
}

/// Open whichever carrier `target` names.
///
/// One place knows the target syntax, so every tool built on this gains a carrier at the same
/// moment rather than one tool at a time. `baud` applies only to a serial target and is ignored by
/// the others; `timeout` only to a network one.
///
/// # Errors
/// [`TransportError::Carrier`] if the carrier will not open, or if the target names a carrier this
/// build was compiled without -- a build missing a feature and a board that is unplugged are both
/// "cannot reach it from here", and the message a tool prints should say which. [`open_failure`]
/// puts one in words.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn open_target(
    target: &str,
    baud: u32,
    timeout: Duration,
) -> Result<AnyTransport, OpenFailure> {
    match classify_target(target) {
        TargetKind::Tcp => {
            #[cfg(feature = "tcp")]
            {
                return TcpTransport::connect(target, timeout).map(AnyTransport::Tcp).map_err(|error| OpenFailure {
                    error,
                    why: (error == TransportError::Carrier).then(|| "nothing accepted a connection at that address, or the name does not resolve".to_owned()),
                });
            }
            #[cfg(not(feature = "tcp"))]
            {
                let _ = timeout;
                Err(TransportError::Carrier.into())
            }
        }
        TargetKind::Usb => {
            #[cfg(feature = "usb")]
            {
                let (vid, pid, serial) = parse_usb_target(target);
                return UsbTransport::open_matching(vid, pid, serial.as_deref()).map(AnyTransport::Usb);
            }
            #[cfg(not(feature = "usb"))]
            Err(TransportError::Carrier.into())
        }
        TargetKind::Serial => {
            #[cfg(feature = "serial")]
            {
                return SerialTransport::open(target, baud).map(AnyTransport::Serial).map_err(OpenFailure::from);
            }
            #[cfg(not(feature = "serial"))]
            {
                let _ = baud;
                Err(TransportError::Carrier.into())
            }
        }
    }
}

/// The carriers this build can actually open, for a tool's usage line and for the message it prints
/// when a target names one that was compiled out.
///
/// A tool that prints the syntax it accepts without checking what it was built with sends the
/// reader to debug a cable for a carrier the binary does not contain.
#[must_use]
pub fn available_carriers() -> &'static [&'static str] {
    &[
        #[cfg(feature = "serial")]
        "serial",
        #[cfg(feature = "usb")]
        "usb",
        #[cfg(feature = "tcp")]
        "tcp",
    ]
}

/// What a [`TransportError::VersionMismatch`] MEANS, as a sentence somebody can act on, naming
/// which end is behind.
///
/// `host` is the version the reporting build speaks -- [`lamella_wire::PROTOCOL_VERSION`] for a
/// tool talking to a board directly. It is a parameter rather than read from the constant so that
/// the direction logic is a pure function of its inputs: the "board is behind" branch cannot be
/// reached at all while `PROTOCOL_VERSION` is 1, and a rule nothing can exercise is a rule nothing
/// checks.
///
/// # Why the sentence lives here and not at each tool
///
/// Three tools report this, and a wording of each tool's own would come out as something like *no
/// answer*, *no HELLO_ACK* or *did not answer a HELLO* -- every one of which says the board is
/// silent. **The board is not silent: it answered, promptly, that it cannot speak to this build.**
/// A sentence written three times is a sentence corrected once, so this is the one copy.
///
/// It states the DIRECTION because that is what decides the remedy, and a reader given two version
/// numbers has to work it out: a target behind the host wants reflashing, a target ahead of it wants
/// newer tools, and those send a person to opposite conclusions.
#[must_use]
pub fn version_mismatch(host: u16, target_min: u16, target_max: u16) -> String {
    if target_max == 0 {
        return format!(
            concat!(
                "it speaks a Lamella Link version this build cannot read, and its reply did not ",
                "decode. This tool speaks version {host}.",
            ),
            host = host,
        );
    }
    let range = if target_min == target_max {
        format!("version {target_min}")
    } else {
        format!("versions {target_min} to {target_max}")
    };
    let remedy = if target_max < host {
        "the BOARD is behind this tool -- flash it with current Lamella firmware"
    } else {
        "this TOOL is behind the board -- update the tools, the board is newer"
    };
    format!(
        concat!(
            "it is running Lamella firmware and it answered, but the two of you share no protocol ",
            "version: it speaks {range} and this tool speaks {host}. {remedy}. Nothing is wrong ",
            "with the cable or the port -- the handshake completed and the answer was a refusal.",
        ),
        range = range,
        host = host,
        remedy = remedy,
    )
}

/// Waits for an answer: polls `transport` until `hear` takes a frame as the answer, or `timeout`
/// passes. `Ok(None)` is the deadline passing first.
///
/// **The deadline is checked after every frame, not only when the carrier falls silent.** A target
/// goes on sending frames that answer nothing a wait is for -- a running program's output, the
/// answers to other requests -- and a wait that read on until silence held past its deadline for as
/// long as they kept coming, which a printing program can make forever. Every wait for an answer in
/// this crate is this function, so the rule has one place to be right.
///
/// `before_each` runs before every poll, so a wait that sends its request again on an interval does
/// so whether or not frames are arriving. `hear` is given each frame and the carrier, so a wait can
/// ask again when an answer arrives out of order; it returns `Ok(Some(answer))` to end the wait,
/// `Ok(None)` to wait on, and an error to end it with that error. The carrier is polled at least
/// once, so a zero `timeout` still takes an answer that has already arrived.
///
/// # Errors
/// The carrier's error, or the error `before_each` or `hear` returns.
pub fn await_answer<C: Transport + ?Sized, T>(
    transport: &mut C,
    timeout: Duration,
    mut before_each: impl FnMut(&mut C) -> Result<(), TransportError>,
    mut hear: impl FnMut(&mut C, lamella_wire::Frame) -> Result<Option<T>, TransportError>,
) -> Result<Option<T>, TransportError> {
    let deadline = Instant::now() + timeout;
    loop {
        before_each(transport)?;
        let frame = transport.poll()?;
        let silent = frame.is_none();
        if let Some(frame) = frame
            && let Some(answer) = hear(transport, frame)?
        {
            return Ok(Some(answer));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        if silent {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// Host driver, blocking: HELLO the target and return the negotiated session (the chosen
/// version + the capability INTERSECTION). `host_caps` is what this host offers -- check
/// the result's caps to pick the PE ([`send_program`]) vs baked ([`send_image`]) path.
///
/// # Errors
/// [`TransportError::Closed`] on timeout or a version `NAK`; otherwise a carrier error.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn hello_blocking(
    transport: &mut impl Transport,
    seq: u16,
    host_caps: lamella_wire::Capabilities,
    timeout: Duration,
) -> Result<lamella_wire::Negotiated, TransportError> {
    use lamella_wire::{Hello, HelloAck, HelloNak, PROTOCOL_VERSION, ProtocolRange, host_finish, msg};
    let hello = Hello {
        range: ProtocolRange { min: PROTOCOL_VERSION, max: PROTOCOL_VERSION },
        caps: host_caps,
    };
    let encoded = hello.encode();
    let mut next_send = Instant::now();
    let answered = await_answer(
        transport,
        timeout,
        |transport| {
            if Instant::now() >= next_send {
                transport.send(msg::HELLO, seq, &encoded)?;
                next_send = Instant::now() + Duration::from_millis(250);
            }
            Ok(())
        },
        |_, frame| match frame.msg_type {
            msg::HELLO_ACK if frame.seq == seq => {
                Ok(HelloAck::decode(&frame.payload).map(|ack| host_finish(&ack, host_caps)))
            }
            msg::HELLO_NAK if frame.seq == seq => {
                let range = HelloNak::decode(&frame.payload)
                    .map_or(ProtocolRange { min: 0, max: 0 }, |nak| nak.target_range);
                Err(TransportError::VersionMismatch { target_min: range.min, target_max: range.max })
            }
            msg::ERROR if frame.seq == seq => Err(lamella_wire::error::refusal(&frame.payload)),
            _ => Ok(None),
        },
    )?;
    answered.ok_or(TransportError::Closed)
}

/// Host driver, blocking convenience for a real (concurrent) target: send the program, then poll for
/// its result until `timeout`. The target runs the runner loop concurrently.
///
/// # Errors
/// [`TransportError::Closed`] on timeout; otherwise a carrier [`TransportError`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn eval_blocking(
    transport: &mut impl Transport,
    seq: u16,
    program: &[u8],
    timeout: Duration,
) -> Result<RunResult, TransportError> {
    send_program(transport, seq, program)?;
    await_result(transport, seq, timeout)
}

/// [`eval_blocking`]'s twin for a PE-less target: send a BAKED image, wait for its result.
///
/// # Errors
/// [`TransportError::Closed`] on timeout; otherwise a carrier [`TransportError`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn eval_image_blocking(
    transport: &mut impl Transport,
    seq: u16,
    image: &[u8],
    timeout: Duration,
) -> Result<RunResult, TransportError> {
    send_image(transport, seq, image)?;
    await_result(transport, seq, timeout)
}

/// What a target said about an artifact transfer: it took the bytes, or it refused a chunk.
///
/// # Why this is not a `bool`
///
/// A `bool` makes a refused transfer easy to walk past. `driver(..)?` propagates only the carrier
/// faults, so a `false` returned from a target that answered promptly and precisely slides through
/// the one operator a caller reaches for first -- and the caller carries on as though the artifact
/// were there. Matching is required to learn anything here, and that is the point.
///
/// **A refusal stays out of the error channel** because it is a NEGOTIATED outcome and not a fault:
/// the carrier worked, the target answered, and the answer was no. Putting it in `Err` would push
/// every caller into matching on error KINDS to tell a negotiation from a broken cable.
///
/// [`TransferAck::Rejected`] carries WHICH chunk, which is the question a refusal actually raises.
/// A bare `false` says it failed and nothing else, so a caller that wants to report or retry has to
/// have tracked the index itself -- state every caller would have to keep in order to use the
/// answer at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferAck {
    /// The target took every chunk it was offered, and every acknowledgement that was compared matched.
    Accepted,
    /// The target refused a chunk. `chunk` is that chunk's index in the plan, counting from zero.
    Rejected {
        /// The index of the refused chunk in the plan that produced it.
        chunk: usize,
    },
    /// The target took a chunk, but its CRC over the prefix it holds is not the CRC of the prefix that
    /// was sent: the flash does not hold the artifact. Reported only when the session has
    /// [`lamella_wire::Capabilities::DEPLOY_PREFIX_CRC`].
    Mismatched {
        /// The index of the chunk whose acknowledgement disagreed.
        chunk: usize,
        /// The CRC of the prefix the host sent.
        sent: u32,
        /// The CRC the target reported over the prefix it read back.
        reported: u32,
    },
    /// The image is larger than the target's deploy window, so NOTHING was sent. The target said
    /// how large its window is when it was asked what it holds; see [`image_too_large`] for the
    /// sentence a host shows.
    TooLarge {
        /// The image's length in bytes.
        image: usize,
        /// The deploy window's length in bytes, as the target reported it.
        window: usize,
    },
    /// The target refused a chunk's RANGE rather than failing to write it. On a deploy that means the
    /// artifact reaches past the target's deploy window; a target that reports its window is refused
    /// before any chunk is sent ([`TooLarge`](Self::TooLarge)), so a deploy meets this only when the
    /// window was not known in advance.
    OutOfRange {
        /// The index of the refused chunk in the plan that produced it.
        chunk: usize,
    },
}

impl TransferAck {
    /// The sentence a host shows for this outcome: [`image_too_large`]'s for
    /// [`TooLarge`](Self::TooLarge), and one of its own for each of the others.
    ///
    /// One sentence per outcome for every host, so a CLI, a debugger and a flashing tool cannot drift
    /// into saying different things about the same answer, or into reporting one outcome in another's
    /// words. `board` is the product the target named in its HELLO, or `None` when it named none. A
    /// sentence starts in lower case and has no closing period, so a host can put its own prefix ahead
    /// of it.
    #[must_use]
    pub fn describe(self, board: Option<&str>) -> String {
        self.describe_as(board, "image")
    }

    /// [`TransferAck::describe`] for a Python bundle, which the sentences call the program.
    #[must_use]
    pub fn describe_program(self, board: Option<&str>) -> String {
        self.describe_as(board, "program")
    }

    /// The sentence for this outcome, naming what was sent `what`.
    fn describe_as(self, board: Option<&str>, what: &str) -> String {
        let place = the_board(board);
        match self {
            Self::Accepted => format!("{place} accepted the whole {what}"),
            Self::Rejected { .. } => format!("{place} could not store the {what}"),
            Self::Mismatched { .. } => {
                format!("{place} does not hold the {what} that was sent: what it stored differs from it")
            }
            Self::TooLarge { image, window } => too_large(board, what, image, window),
            Self::OutOfRange { .. } => {
                format!("the {what} is too large for {place}: it reaches past its program area")
            }
        }
    }
}

/// How a sentence names the board: "the" and its product name, or "this board" when it named none.
fn the_board(board: Option<&str>) -> String {
    board.map_or_else(|| "this board".to_string(), |name| format!("the {name}"))
}

/// A display name for a Lamella Link `product_model` code, or `None` for UNKNOWN / a model the registry does not
/// name. DERIVES from [`lamella_wire::product_model::name`] -- the ONE canonical value -> name map -- so it cannot
/// drift from the registry. (Hand-mirroring it drifted twice: "SAM E54" for canonical "SAME54", and four boards
/// missing entirely.) UNKNOWN maps to `None` rather than the canonical "custom board", so a host with nothing to
/// identify stays silent rather than naming a board that was never named.
#[must_use]
pub fn board_name(model: u16) -> Option<&'static str> {
    if model == lamella_wire::product_model::UNKNOWN {
        return None;
    }
    lamella_wire::product_model::name(model)
}

/// One resident runtime of the board a session reached, as a person reads it: the language it runs,
/// the managed library of a C# runtime, and the image format the runtime loads when its board states
/// one -- `Python, image format 0x8001 (pre-release 1)`, or `C#, abi 3 hash 0x... library 1.0.0.0
/// build 1.0.0.0`.
///
/// **THE LIBRARY's FIELDS ARE THE C# RUNTIME's ALONE.** No other runtime carries a managed library, so
/// its fields are zeros, and zeros printed as a version read as one.
#[must_use]
pub fn describe_runtime(negotiated: &lamella_wire::Negotiated, surface: &lamella_wire::Surface) -> String {
    use lamella_wire::image_format::{LOADS_NONE, PRE_RELEASE};
    use lamella_wire::msg::tier;
    let mut line = match surface.tier {
        tier::CIL => "C#".to_owned(),
        tier::PYTHON => "Python".to_owned(),
        tier::ECMASCRIPT => "JavaScript".to_owned(),
        tier::NATIVE => "native code".to_owned(),
        other => format!("tier {other}"),
    };
    if surface.tier == tier::CIL {
        let (v, f) = (surface.lib_version, surface.lib_file_version);
        line.push_str(&format!(
            ", abi {} hash {:#018x} library {}.{}.{}.{} build {}.{}.{}.{}",
            surface.abi, surface.hash, v[0], v[1], v[2], v[3], f[0], f[1], f[2], f[3]
        ));
    }
    match negotiated.image_format(surface.tier) {
        None => {}
        Some(LOADS_NONE) => line.push_str(", loads no image"),
        Some(format) if format & PRE_RELEASE != 0 => {
            line.push_str(&format!(", image format {format:#06x} (pre-release {})", format & !PRE_RELEASE));
        }
        Some(format) => line.push_str(&format!(", image format {format:#06x}")),
    }
    line
}

/// The sentence a host shows when an image does not fit the board's deploy window
/// ([`TransferAck::TooLarge`]): both sizes, the board, and that nothing was sent.
///
/// One sentence for every host, so a CLI, a debugger and a flashing tool cannot drift into saying
/// three different things about the same refusal. `board` is the product the target named in its
/// HELLO, or `None` when it named none.
#[must_use]
pub fn image_too_large(board: Option<&str>, image: usize, window: usize) -> String {
    too_large(board, "image", image, window)
}

/// [`image_too_large`], naming what was sent `what`.
fn too_large(board: Option<&str>, what: &str, len: usize, window: usize) -> String {
    let over = len.saturating_sub(window);
    let place = the_board(board);
    format!(
        "the {what} is {len} bytes, {over} more than the {window}-byte program area on {place}, \
         so nothing was sent"
    )
}

/// What running a loaded artifact did: it ran, or the target refused the transfer and nothing
/// started.
///
/// The second outcome exists because a LOAD is chunked and each chunk is acknowledged, so a target
/// can decline the bytes -- an arena that cannot hold them is the ordinary case on a small part.
/// Reporting that as a carrier fault would send a reader to look at a cable for a board that
/// answered immediately and exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// The artifact crossed, started, and finished. The result is the program's own.
    Ran(RunResult),
    /// The target refused a chunk of the transfer, so nothing started. `chunk` is its index.
    Rejected {
        /// The index of the refused chunk in the plan that produced it.
        chunk: usize,
    },
}

/// Whether one transfer status means the chunk was ACCEPTED.
///
/// `written, cannot read back` is an acceptance and not a failure, and reading it the other way
/// would abort a legitimate deploy: it is what a target says when it is holding back a partial flash
/// write unit, in preference to reporting a read-back match over bytes that are not in flash yet.
/// The two refusals are a failed write and a rejected range.
///
/// ONE definition, because several drivers ask it. The status carries more than an acceptance --
/// a CRC over the memory as assembled or the flash as read back -- and a caller that wants that
/// reads the reply itself.
fn transfer_accepted(payload: &[u8]) -> bool {
    use lamella_wire::msg::xfer;
    matches!(payload.first().copied(), Some(xfer::MATCHED) | Some(xfer::WRITTEN_NOT_READ_BACK))
}

/// What one deploy chunk's acknowledgement says, by the rule on [`lamella_wire::msg::XFER_RESULT`]:
/// the chunk was refused, or accepted -- and when `expected` is the CRC of the prefix that was sent,
/// a `MATCHED` acknowledgement whose CRC differs is [`TransferAck::Mismatched`].
///
/// Every deploy path, blocking or not, decides here, so which acknowledgements are compared cannot
/// differ between them. Pass `expected` only for a session with
/// [`lamella_wire::Capabilities::DEPLOY_PREFIX_CRC`].
///
/// # Errors
/// [`TransportError::MalformedReply`] when a compared acknowledgement carries no CRC.
fn deploy_chunk_outcome(
    reply: &[u8],
    chunk: usize,
    expected: Option<u32>,
) -> Result<TransferAck, TransportError> {
    use lamella_wire::msg::xfer;
    if reply.first() == Some(&xfer::RANGE_REJECTED) {
        return Ok(TransferAck::OutOfRange { chunk });
    }
    if !transfer_accepted(reply) {
        return Ok(TransferAck::Rejected { chunk });
    }
    let (Some(sent), Some(&xfer::MATCHED)) = (expected, reply.first()) else {
        return Ok(TransferAck::Accepted);
    };
    let Some(reported) = transfer_word(reply) else {
        return Err(TransportError::MalformedReply { msg_type: deploy::XFER_RESULT });
    };
    Ok(if reported == sent { TransferAck::Accepted } else { TransferAck::Mismatched { chunk, sent, reported } })
}

/// The `u32` an `XFER_RESULT` carries after its status byte, or `None` when the reply is too short
/// to hold one. What it means depends on the request it answers -- a prefix CRC for a deploy chunk,
/// the bytes erased for a clear -- so each reader decides, and this only decodes.
fn transfer_word(reply: &[u8]) -> Option<u32> {
    let bytes = reply.get(1..5)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Host driver, blocking: persist `image` to the target's flash (it boots on reset), or
/// -- with `image` empty -- clear the deployed image (un-deploy), and say what the target answered.
/// A clear is [`TransferAck::Accepted`] when the target cleared, and a refusal of chunk 0 otherwise.
///
/// A non-empty image goes through [`deploy_image_blocking`] rather than a second code path: the
/// deploy op is chunked without exception now, and a single-frame image is its degenerate one-chunk
/// case. That is what keeps the artifact kind on every frame, so an interrupted transfer cannot be
/// misread as a partial artifact of another kind. No acknowledgement's CRC is compared here; a
/// caller that wants them compared calls [`deploy_image_blocking`] with the negotiated capabilities.
///
/// # Errors
/// [`TransportError::Refused`] at once when the target answers `ERROR`, [`TransportError::Closed`]
/// on timeout; otherwise a carrier [`TransportError`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn deploy_blocking(
    transport: &mut impl Transport,
    seq: u16,
    image: &[u8],
    timeout: Duration,
) -> Result<TransferAck, TransportError> {
    if !image.is_empty() {
        return deploy_image_blocking(transport, seq, image, CHUNK_DATA_CAP, timeout, lamella_wire::Capabilities(0));
    }
    clear_deployed_blocking(transport, seq, timeout).map(|cleared| cleared.ack)
}

/// What a target answered when it was told to clear its deployed image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cleared {
    /// The answer itself: [`TransferAck::Accepted`] when the target cleared, and a refusal of
    /// chunk 0 when it did not finish.
    pub ack: TransferAck,
    /// How many bytes of flash the target erased, from a target that says. `None` is a target that
    /// does not report it, never one that erased nothing.
    pub erased: Option<u32>,
}

/// Host driver, blocking: clear the deployed image (un-deploy), and say what the target answered,
/// with how many bytes it erased where it reports that.
///
/// The count travels in the acknowledgement's `u32`, where a deploy chunk's carries its prefix CRC,
/// and a target that does not report it sends 0 there -- so 0 is read as "not said".
///
/// # Errors
/// [`TransportError::Refused`] at once when the target answers `ERROR`, [`TransportError::Closed`]
/// on timeout; otherwise a carrier [`TransportError`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn clear_deployed_blocking(
    transport: &mut impl Transport,
    seq: u16,
    timeout: Duration,
) -> Result<Cleared, TransportError> {
    transport.send(deploy::DEPLOY_CLEAR, seq, &[])?;
    let reply = await_transfer_reply(transport, seq, timeout)?;
    let ack = deploy_chunk_outcome(&reply, 0, None)?;
    let erased = transfer_word(&reply).filter(|&count| ack == TransferAck::Accepted && count != 0);
    Ok(Cleared { ack, erased })
}

/// The largest image slice one `DEPLOY_IMAGE` frame can carry: the frame's `u16` LEN cap, less the
/// 8-byte `(offset, total)` header this payload puts ahead of the bytes, rounded DOWN to 512 bytes
/// -- the LARGEST write granularity any supported target requires, so a chunk this size starts
/// on a write unit whichever board receives it.
///
/// **512 is a CEILING over the supported targets, not the write unit of any particular one.** A
/// target's write unit is a property of its flash controller and nothing on the wire carries it, so
/// rounding to the largest one any supported target requires is what makes a single number safe for
/// all of them. It is not a claim that a given board wants 512.
///
/// **This is a bound on what the wire can carry, not on throughput.** A frame's `LEN` is a `u16`
/// ([`lamella_wire::MAX_PAYLOAD`]), and a chunk spends 8 of those bytes on
/// `(offset, total)` before any image byte.
///
/// Without the refusal below it would be a bound on SILENT CORRUPTION: an `encode_frame` answering
/// an over-long payload by dropping the tail and CRCing what was left leaves the frame well formed,
/// so the target cannot tell it received a short chunk. An over-long payload is refused instead
/// ([`lamella_wire::TransportError::PayloadTooLarge`]), so exceeding this cap ABORTS a deploy rather
/// than completing one that leaves a hole in the image. **The cap is no less necessary for that; it
/// is what keeps a caller's `chunk-bytes` from reaching the refusal at all.**
///
/// Not gated behind the carrier features the deploy driver needs, so the arithmetic stays testable
/// without one.
pub const CHUNK_DATA_CAP: usize = ((u16::MAX as usize - 8) / 512) * 512;

/// Why a host must not send `image` to a board whose C# runtime loads the format `board`, as the
/// board's HELLO stated it, or `None` when it may: one sentence, the one every host and firmware gives
/// ([`lamella_wire::image_format`]).
///
/// The image's own format is asked first: an image file of another format than this Lamella writes,
/// or bytes without an image's magic, is answered with the file's remedy, whatever the board loads,
/// because a format this host does not write need not order with the board's. So is an image that
/// holds no program the board's boot runs, by the checks that boot makes of an image's bytes
/// ([`lamella_cil_runtime::baked_image_holds_a_program`]): no entry point, a directory or an arena past
/// the file's end, content that does not hash to the checksum its header records, or a directory that
/// is not this format's; sending it would erase the program the board holds and leave nothing to run. Only
/// an image that holds a program is compared with the board's format, where a board that stated no
/// format loads none this host writes. A host asks before it takes the board back from a program it
/// runs, so a refused image leaves the board as it was.
#[must_use]
pub fn image_refusal(image: &[u8], board: Option<u16>) -> Option<&'static str> {
    use lamella_cil_runtime::BAKED_IMAGE_FORMAT;
    use lamella_wire::image_format::{REBUILD_IMAGE, file_refusal, refusal};
    file_refusal(lamella_cil_runtime::baked_image_format(image), BAKED_IMAGE_FORMAT)
        .or_else(|| (!lamella_cil_runtime::baked_image_holds_a_program(image)).then_some(REBUILD_IMAGE))
        .or_else(|| refusal(board, BAKED_IMAGE_FORMAT))
}

/// Host driver, blocking: deploy a baked image to flash in CHUNKS, and say what the
/// acknowledgements said. Chunked so that an image larger than one wire frame can cross, because a
/// frame's LEN is a `u16`. Sends `DEPLOY_IMAGE(offset, total, bytes)` frames in ascending order,
/// waiting for each `XFER_RESULT` acknowledgement before the next, and stops at the first that is
/// not an acceptance. `chunk_len` must be a multiple of the TARGET's flash write unit, so that each
/// chunk starts on one. Its UPPER bound is enforced here rather than required of the caller (see
/// [`CHUNK_DATA_CAP`]); the alignment is NOT, and cannot be -- see below.
///
/// **An image larger than the target's deploy window is refused before any of it is sent**
/// ([`TransferAck::TooLarge`]): the target is asked what it holds first, under the same `seq`, and
/// its answer carries the window. A target that does not report one is deployed to as before.
///
/// When `session_caps` has [`lamella_wire::Capabilities::DEPLOY_PREFIX_CRC`], the CRC in each
/// [`lamella_wire::msg::xfer::MATCHED`] acknowledgement is compared with the CRC of the image up to the
/// end of that chunk, so a flash that does not hold what was sent is reported at the first chunk
/// where it differs rather than discovered at boot. Without it nothing is compared, because the
/// target's CRC covers something else. Pass [`lamella_wire::Negotiated::caps`], so that both ends
/// have agreed to the rule.
///
/// [`TransferAck::describe`] words the answer, in the one sentence every host shows for it.
///
/// # The write unit is a per-board fact this call cannot check
///
/// It is not one number: across the supported targets the accepted offset must be a multiple of
/// anything from 4 bytes to 512. **Nothing in the handshake or the manifest carries which**, so a
/// caller choosing `chunk_len` is choosing against a board property it has no way to read. Passing
/// [`CHUNK_DATA_CAP`]'s 512-byte granularity is safe on every supported target; anything smaller is
/// safe only where the target's own unit divides it.
///
/// **An unaligned chunk is not uniformly refused**, so the symptom of a wrong `chunk_len` depends on
/// which target received it -- which is the reading that gets blamed on the board.
///
/// [`lamella_wire::Negotiated::max_chunk_data`] answers the OTHER half -- how much the target's
/// carrier can absorb -- and a caller must satisfy both. On a small ring the two can be jointly
/// unsatisfiable: a 256-byte receive ring cannot carry a 512-byte-aligned chunk at all, and that is
/// a fact about the board rather than something a caller can pick its way around.
///
/// # The first chunk waits longer
///
/// A target clears its deploy window before it writes the first chunk, and answers only then, so
/// the first acknowledgement is given `timeout` and the time a window of the size the target
/// reports may take to clear. Every later chunk is given `timeout`.
///
/// # Errors
/// [`TransportError::Refused`] at once when the target answers `ERROR`,
/// [`TransportError::MalformedReply`] when a compared acknowledgement carries no CRC, and
/// [`TransportError::Closed`] if a chunk goes unacknowledged past its wait; otherwise a carrier
/// [`TransportError`].
pub fn deploy_image_blocking(
    transport: &mut impl Transport,
    seq: u16,
    image: &[u8],
    chunk_len: usize,
    timeout: Duration,
    session_caps: lamella_wire::Capabilities,
) -> Result<TransferAck, TransportError> {
    deploy_image_with_progress(transport, seq, image, chunk_len, timeout, session_caps, &mut |_| {})
}

/// [`deploy_image_blocking`], telling `progress` how many bytes of the image the target has
/// acknowledged each time another chunk's acknowledgement arrives -- so a host can show a deploy
/// that takes seconds as one that is moving, rather than as silence.
///
/// `progress` hears only what the target ACKNOWLEDGED, never what was merely sent: a chunk on the
/// wire is not yet in the target's flash.
///
/// # Errors
/// As [`deploy_image_blocking`].
pub fn deploy_image_with_progress(
    transport: &mut impl Transport,
    seq: u16,
    image: &[u8],
    chunk_len: usize,
    timeout: Duration,
    session_caps: lamella_wire::Capabilities,
    progress: &mut dyn FnMut(usize),
) -> Result<TransferAck, TransportError> {
    deploy_image_reporting(transport, seq, image, chunk_len, timeout, session_caps, &mut |event| {
        if let DeployProgress::Acknowledged(written) = event {
            progress(written);
        }
    })
}

/// What [`deploy_image_reporting`] tells its caller while a deploy goes, in the order it happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeployProgress {
    /// The first chunk is sent, and its acknowledgement is awaited for up to `wait`: longer than
    /// the wait every chunk has, because the target clears its deploy window first, which is
    /// `expected` to take as long as [`CLEAR_EXPECTED_PER_MIB`] gives that window. Told once,
    /// before that wait, and only when the target reported a window, so only when it is longer.
    Clearing { wait: Duration, expected: Duration },
    /// The target has acknowledged this many bytes of the image.
    Acknowledged(usize),
}

/// [`deploy_image_with_progress`], telling `report` too when the first chunk's acknowledgement is
/// awaited for longer than every other chunk's, before that wait begins: a host can then say why
/// the deploy is silent for as long as a large window takes to clear.
///
/// # Errors
/// As [`deploy_image_blocking`].
fn deploy_image_reporting(
    transport: &mut impl Transport,
    seq: u16,
    image: &[u8],
    chunk_len: usize,
    timeout: Duration,
    session_caps: lamella_wire::Capabilities,
    report: &mut dyn FnMut(DeployProgress),
) -> Result<TransferAck, TransportError> {
    use lamella_wire::crc32;
    let window = match window_before_deploy(transport, seq, image.len(), timeout) {
        Ok(window) => window,
        Err(refused) => return Ok(refused),
    };
    let first_wait = timeout.saturating_add(first_chunk_allowance(window));
    let chunk_len = chunk_len.clamp(1, CHUNK_DATA_CAP);
    let compare = session_caps.has(lamella_wire::Capabilities::DEPLOY_PREFIX_CRC);
    let total = image.len() as u32;
    let mut offset = 0usize;
    let mut chunk = 0usize;
    let mut sent = 0u32;
    while offset < image.len() {
        let end = (offset + chunk_len).min(image.len());
        let mut payload = Vec::with_capacity(8 + (end - offset));
        payload.extend_from_slice(&(offset as u32).to_le_bytes());
        payload.extend_from_slice(&total.to_le_bytes());
        payload.extend_from_slice(&image[offset..end]);
        transport.send(deploy::DEPLOY_IMAGE, seq, &payload)?;
        sent = crc32::update(sent, &image[offset..end]);
        let wait = if chunk == 0 { first_wait } else { timeout };
        if chunk == 0 && first_wait > timeout {
            report(DeployProgress::Clearing { wait, expected: expected_clear(window) });
        }
        let outcome = await_transfer_ack(transport, seq, chunk, compare.then_some(sent), wait)?;
        if outcome != TransferAck::Accepted {
            return Ok(outcome);
        }
        offset = end;
        chunk += 1;
        report(DeployProgress::Acknowledged(offset));
    }
    Ok(TransferAck::Accepted)
}

/// Load `artifact` into the target's RAM as `kind`, [`load::LOAD_IMAGE`] or [`load::LOAD_BUNDLE`], in
/// chunks of at most `chunk_len` bytes, each acknowledged before the next is sent, telling `progress`
/// how many bytes the target has acknowledged after each.
///
/// **A LOAD STARTS NOTHING AND KEEPS NOTHING.** The artifact stays in the target's RAM until its next
/// reset, and an [`exec::EXEC`] from [`exec::exec_source::LOADED`] starts it. A bundle's chunks start on
/// a word, as its loader asks; an image's start anywhere, since RAM has no page to align to.
///
/// # Errors
/// [`TransportError::Refused`] at once when the target answers `ERROR`, and [`TransportError::Closed`]
/// if a chunk goes unacknowledged past `timeout`; otherwise a carrier [`TransportError`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub(crate) fn load_reporting(
    transport: &mut impl Transport,
    seq: u16,
    kind: u8,
    artifact: &[u8],
    chunk_len: usize,
    timeout: Duration,
    progress: &mut dyn FnMut(usize),
) -> Result<TransferAck, TransportError> {
    let chunk_len = if kind == load::LOAD_BUNDLE {
        let len = chunk_len.clamp(4, BUNDLE_CHUNK_DATA_CAP);
        len - len % 4
    } else {
        chunk_len.clamp(1, CHUNK_DATA_CAP)
    };
    let total = artifact.len() as u32;
    let mut offset = 0usize;
    let mut chunk = 0usize;
    loop {
        let end = (offset + chunk_len).min(artifact.len());
        let mut payload = Vec::with_capacity(8 + (end - offset));
        payload.extend_from_slice(&(offset as u32).to_le_bytes());
        payload.extend_from_slice(&total.to_le_bytes());
        payload.extend_from_slice(&artifact[offset..end]);
        transport.send(kind, seq, &payload)?;
        let outcome = await_transfer_ack(transport, seq, chunk, None, timeout)?;
        if outcome != TransferAck::Accepted {
            return Ok(outcome);
        }
        offset = end;
        chunk += 1;
        progress(offset);
        if offset >= artifact.len() {
            return Ok(TransferAck::Accepted);
        }
    }
}

/// How many image bytes one deploy chunk carries to a target reached over `carrier`, on the session
/// `session` negotiated.
///
/// **A target that said what one frame of its carrier can absorb is sent that much**, up to 8 KiB.
/// One that said nothing is sent by what its carrier is:
///
/// - Over USB or TCP, 8 KiB. Both carriers hold back what the target has not taken yet, so a frame
///   cannot outrun the target's buffer, and fewer round trips is the whole of the speed.
/// - Over a serial line, 256 bytes. A serial target drains its line into a fixed ring, a full ring
///   drops, and the rings in this tree run 256, 512 and 4,096 bytes.
///
/// The result is a multiple of 256 bytes whenever it is at least that, so each chunk starts on the
/// flash write unit of every board whose unit is 256 bytes or a divisor of it. Below that it is the
/// largest power of two that fits, so each chunk starts on the unit of every board whose unit is no
/// larger. A carrier that cannot take a 256-byte chunk has a small receive ring, and the boards with
/// one write in small units: the nRF51 and nRF52833 by the word, the SAMD21 by its 64-byte page. A
/// board whose unit is larger than its carrier can carry cannot take a deploy over that carrier.
#[must_use]
pub fn deploy_chunk_len(session: &lamella_wire::Negotiated, carrier: TargetKind) -> usize {
    const ROOMY: usize = 8 * 1024;
    const SERIAL: usize = 256;
    let len = match session.max_inbound_payload {
        Some(_) => session.max_chunk_data().min(ROOMY),
        None if carrier == TargetKind::Serial => SERIAL,
        None => ROOMY,
    };
    if len >= SERIAL { len - len % SERIAL } else { len.checked_ilog2().map_or(0, |bits| 1 << bits) }
}

/// The largest bundle slice one frame can carry: the frame's `u16` LEN cap, less the 8-byte
/// `(offset, total)` header every chunk carries, rounded DOWN to a 4-byte word.
///
/// # Why this is not published
///
/// A published constant is the one form that cannot stay flexible, because it invites arithmetic
/// at a call site: `((u16::MAX - 8) / 4) * 4` publishes an 8-byte header and a `u16` length field
/// AS A NUMBER, and every caller who computes with it is silently wrong the day either changes.
/// It is also unnecessary -- [`BundleChunks::new`] clamps, so passing the bundle's own length is
/// correct without a caller ever seeing the cap.
///
/// **The alignment is the target's, not a preference.** A bundle is written to flash with word
/// stores, so `deploy_bundle_chunk` REFUSES an `offset % 4 != 0` outright. That makes an unaligned
/// `chunk_len` fail on the SECOND frame rather than the first -- chunk zero is always aligned -- which
/// is the reading that sends someone to look at the bundle instead of at the caller's chunk size.
///
/// NOTE: this is a smaller word than [`CHUNK_DATA_CAP`]'s 512, and deliberately a separate
/// constant. A baked image must start each chunk on a 512-byte flash PAGE because the image path
/// erases per page; the bundle path erases once up front, so word alignment is all its stores
/// require. Reusing the image cap here would work, and would quietly demand 128x more alignment
/// than the target asks for.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub(crate) const BUNDLE_CHUNK_DATA_CAP: usize = ((u16::MAX as usize - 8) / 4) * 4;

/// Host driver: put ONE planned chunk of a bundle on the wire as a LOAD -- into the target's RAM,
/// without persisting it. The ack is the caller's to collect with [`try_recv_bundle_ack`].
///
/// The mirror of [`send_bundle_chunk`], which puts the same planned chunk in the persistent region
/// instead. Both take a frame from [`BundleChunks`]: the two halves of the transfer differ only in
/// where the bytes land, so they share one plan, one chunk shape and one reply.
///
/// **A LOAD STARTS NOTHING.** It places an artifact and stops there; starting it is a separate op,
/// which is what makes the same transfer usable for running now and for inspecting before running.
///
/// A bundle is an artifact the target loads through a front end rather than a baked image, so this
/// is the path a Python bundle takes and a baked image never does.
///
/// **GATE ON [`lamella_wire::Capabilities::BUNDLE`], from the `HELLO_ACK`**, which
/// [`hello_blocking`] already returns -- the bit exists precisely so a host can decide without a
/// round trip. This follows the house contract that the CALLER picks the path from the negotiated
/// caps, the same way it picks `send_program` vs `send_image`. Calling it against a target without
/// the bit is not unsafe -- the target refuses by name and this reports
/// [`TransportError::Refused`] promptly rather than timing out -- but it spends a round trip to
/// learn what the session already knew.
///
/// # Errors
/// Propagates a [`TransportError`] from the carrier.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn send_run_bundle(
    transport: &mut impl Transport,
    seq: u16,
    chunk: &[u8],
) -> Result<(), TransportError> {
    transport.send(load::LOAD_BUNDLE, seq, chunk)
}

/// Host driver, blocking: load `bundle` into the target's RAM chunk by chunk, then start it and wait
/// for the result.
///
/// **A CONVENIENCE OVER [`BundleChunks`], [`send_run_bundle`] AND [`try_recv_bundle_ack`], NOT THE
/// CONTRACT.** A host with an event loop, a cancel button or an agent behind it drives those three
/// and owns its own waiting; nothing here needs a thread.
///
/// # Choosing `timeout`
///
/// It bounds each WAIT, not the call: one wait per chunk acknowledged, then one for the program to
/// finish. So it is governed by two things a caller knows and this function does not -- how long a
/// round trip takes on the carrier in use, and how long the PROGRAM runs.
///
/// The transfer term is arithmetic: a bundle divided by the frame size, times a round trip. Over a
/// serial carrier at 115200 baud a full frame is about 5.7 seconds of line time, so a per-wait
/// bound under that will time out a transfer that is proceeding normally. The program term has no
/// formula at all -- a blink never returns.
///
/// Worked example: a 40 KB bundle over a 115200 carrier crosses in one frame, so a wait of 30
/// seconds covers the transfer with room, and the choice is then entirely about the program. There
/// is deliberately no default constant here: a value that suits a test suite would silently cut off
/// a program somebody meant to watch.
///
/// # Errors
/// [`TransportError::Refused`] if the target does not implement the op, [`TransportError::Closed`]
/// on timeout; otherwise a carrier [`TransportError`].
///
/// A target REFUSING a chunk is not among them: it is [`RunOutcome::Rejected`], because the carrier
/// worked and the target answered.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn run_bundle_blocking(
    transport: &mut impl Transport,
    seq: u16,
    bundle: &[u8],
    timeout: Duration,
) -> Result<RunOutcome, TransportError> {
    let mut chunks = BundleChunks::new(bundle, BUNDLE_CHUNK_DATA_CAP);
    let mut index = 0usize;
    while let Some(chunk) = chunks.next() {
        send_run_bundle(transport, seq, &chunk)?;
        if let TransferAck::Rejected { chunk } | TransferAck::OutOfRange { chunk } =
            await_transfer_ack(transport, seq, index, None, timeout)?
        {
            return Ok(RunOutcome::Rejected { chunk });
        }
        index += 1;
    }
    transport.send(exec::EXEC, seq, &[exec::exec_source::LOADED, 0])?;
    Ok(RunOutcome::Ran(await_result(transport, seq, timeout)?))
}

/// Wait for one chunk's transfer ack: [`await_transfer_reply`], read by the deploy rule.
fn await_transfer_ack(
    transport: &mut impl Transport,
    seq: u16,
    chunk: usize,
    expected: Option<u32>,
    timeout: Duration,
) -> Result<TransferAck, TransportError> {
    deploy_chunk_outcome(&await_transfer_reply(transport, seq, timeout)?, chunk, expected)
}

/// Wait for the `XFER_RESULT` answering `seq`: [`try_recv_transfer_reply`] until it answers or
/// `timeout` passes, then the reply's payload.
///
/// Every transfer acknowledged by `XFER_RESULT` waits here -- an image, a clear, and a bundle
/// deployed or loaded -- so a target that answers `ERROR` is a refusal on all of them rather than a
/// wait on some.
fn await_transfer_reply(
    transport: &mut impl Transport,
    seq: u16,
    timeout: Duration,
) -> Result<Vec<u8>, TransportError> {
    await_answer(transport, timeout, |_| Ok(()), |_, frame| transfer_reply(frame, seq))?
        .ok_or(TransportError::Closed)
}

/// **DEPLOYING a BUNDLE: the protocol, stated once.** A bundle persists to the target's deploy
/// region so it boots on reset -- the bundle counterpart of [`deploy_image_blocking`].
///
/// **GATE ON [`lamella_wire::Capabilities::BUNDLE`]**, as for [`run_bundle_blocking`].
///
/// **Payload is ALWAYS `[offset u32][total u32][bytes]`**, so a bundle that fits one frame is the
/// degenerate one-chunk case rather than a second code path -- the protocol pays eight bytes on a
/// small bundle to keep the artifact kind on EVERY frame, so an interrupted transfer cannot be
/// misread as a partial artifact of another kind.
///
/// The chunk plan for a bundle deploy: **pure arithmetic, no I/O, no waiting.**
///
/// Every rule that decides what goes on the wire lives here and nowhere else: the clamp, the word
/// rounding, and the single frame an EMPTY bundle is still due. A host that drives its own event loop
/// iterates this and sends each chunk when it likes; [`deploy_bundle_blocking`] is one caller of it,
/// not the definition of the protocol.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub struct BundleChunks<'a> {
    bundle: &'a [u8],
    chunk_len: usize,
    offset: usize,
    done: bool,
    /// The CRC of every byte planned so far. See [`BundleChunks::prefix_crc`].
    crc: u32,
}

#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
impl<'a> BundleChunks<'a> {
    /// Plan `bundle` into frames of at most `chunk_len` payload bytes.
    ///
    /// `chunk_len` is clamped to [`BUNDLE_CHUNK_DATA_CAP`] and rounded DOWN to a 4-byte word, and
    /// floored at one word: the target refuses an unaligned offset, an over-long payload aborts the
    /// deploy rather than short-writing it, and a zero would never advance. Rounding down rather
    /// than refusing keeps the obvious "send it in one frame" call -- passing the bundle's own
    /// length -- working on an odd-sized bundle.
    #[must_use]
    pub fn new(bundle: &'a [u8], chunk_len: usize) -> Self {
        Self {
            bundle,
            chunk_len: (chunk_len.min(BUNDLE_CHUNK_DATA_CAP) / 4 * 4).max(4),
            offset: 0,
            done: false,
            crc: 0,
        }
    }

    /// The next frame payload -- `[offset u32][total u32][bytes]` -- or `None` when the bundle is
    /// fully planned.
    ///
    /// **An EMPTY bundle yields exactly ONE frame** (`offset = 0, total = 0`): the target erases
    /// the header and commits a zero length, which is how it records that nothing is deployed.
    /// Yielding nothing would report a clear that never happened. Discarding a transfer is a
    /// different thing and has its own op.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Vec<u8>> {
        if self.done {
            return None;
        }
        let end = (self.offset + self.chunk_len).min(self.bundle.len());
        let total = self.bundle.len() as u32;
        let mut payload = Vec::with_capacity(8 + (end - self.offset));
        payload.extend_from_slice(&(self.offset as u32).to_le_bytes());
        payload.extend_from_slice(&total.to_le_bytes());
        payload.extend_from_slice(&self.bundle[self.offset..end]);
        self.crc = lamella_wire::crc32::update(self.crc, &self.bundle[self.offset..end]);
        self.offset = end;
        self.done = self.offset >= self.bundle.len();
        Some(payload)
    }

    /// The CRC of the bundle up to the end of the last planned frame: what a target with
    /// [`lamella_wire::Capabilities::DEPLOY_PREFIX_CRC`] reports when it deploys that frame. Pass it to
    /// [`try_recv_deploy_ack`].
    #[must_use]
    pub fn prefix_crc(&self) -> u32 {
        self.crc
    }
}

/// Host driver: put one planned chunk on the wire. The ack is the caller's to collect.
///
/// # Errors
/// Propagates a [`TransportError`] from the carrier.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn send_bundle_chunk(
    transport: &mut impl Transport,
    seq: u16,
    chunk: &[u8],
) -> Result<(), TransportError> {
    transport.send(deploy::DEPLOY_BUNDLE, seq, chunk)
}

/// Host driver: poll for one chunk's `XFER_RESULT` (non-blocking; `Ok(None)` if it is not in yet).
/// It compares no CRC; [`try_recv_deploy_ack`] does, for a deploy under the prefix rule.
///
/// `chunk` is the index of the chunk this poll is FOR, and it is an argument because only the
/// caller knows it: the reply carries the request's sequence number, not a position in a plan.
/// Passing it is what lets a [`TransferAck::Rejected`] answer the question it raises without the
/// caller having tracked the index alongside.
///
/// `Ok(None)` means ONE thing -- the answer has not arrived yet -- so a target that does not
/// implement the op comes back as [`TransportError::Refused`] rather than as a caller polling a
/// healthy link to its deadline and blaming the cable. Each call takes at most one frame, so a
/// target's other traffic cannot hold it.
///
/// # Errors
/// [`TransportError::Refused`] when the target answered `ERROR` for this sequence; otherwise a
/// carrier [`TransportError`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn try_recv_bundle_ack(
    transport: &mut impl Transport,
    seq: u16,
    chunk: usize,
) -> Result<Option<TransferAck>, TransportError> {
    try_recv_deploy_ack(transport, seq, chunk, None)
}

/// Host driver: [`try_recv_bundle_ack`], comparing a `MATCHED` acknowledgement's CRC with `expected`
/// -- the [`BundleChunks::prefix_crc`] of the chunk this poll is for -- by the rule on
/// [`lamella_wire::msg::XFER_RESULT`]. Pass `None` for a session without
/// [`lamella_wire::Capabilities::DEPLOY_PREFIX_CRC`], and nothing is compared.
///
/// # Errors
/// As [`try_recv_bundle_ack`], and [`TransportError::MalformedReply`] when a compared acknowledgement
/// carries no CRC.
pub fn try_recv_deploy_ack(
    transport: &mut impl Transport,
    seq: u16,
    chunk: usize,
    expected: Option<u32>,
) -> Result<Option<TransferAck>, TransportError> {
    try_recv_transfer_reply(transport, seq)?
        .map(|reply| deploy_chunk_outcome(&reply, chunk, expected))
        .transpose()
}

/// The payload of the `XFER_RESULT` answering `seq` if it has arrived, or `Ok(None)`. One look:
/// at most one frame is taken, so a target's other traffic cannot hold the caller.
///
/// # Errors
/// [`TransportError::Refused`] when the target answered `ERROR` for this sequence; otherwise a
/// carrier [`TransportError`].
fn try_recv_transfer_reply(transport: &mut impl Transport, seq: u16) -> Result<Option<Vec<u8>>, TransportError> {
    await_answer(transport, Duration::ZERO, |_| Ok(()), |_, frame| transfer_reply(frame, seq))
}

/// The payload of `frame` when it is the `XFER_RESULT` answering `seq`, and `Ok(None)` when it
/// answers something else.
///
/// # Errors
/// [`TransportError::Refused`] when the frame is the target's `ERROR` for this sequence.
fn transfer_reply(frame: lamella_wire::Frame, seq: u16) -> Result<Option<Vec<u8>>, TransportError> {
    if frame.seq != seq {
        return Ok(None);
    }
    if frame.msg_type == deploy::XFER_RESULT {
        return Ok(Some(frame.payload));
    }
    if frame.msg_type == lamella_wire::msg::ERROR {
        return Err(lamella_wire::error::refusal(&frame.payload));
    }
    Ok(None)
}

/// Host driver, blocking: send every chunk and wait for each ack. Returns whether every chunk was
/// accepted.
///
/// **A CONVENIENCE OVER [`BundleChunks`], [`send_bundle_chunk`] AND [`try_recv_bundle_ack`], NOT THE
/// CONTRACT.** The protocol is those three; this is the one waiting policy that suits a CLI. A host
/// with an event loop drives the same three and never blocks.
///
/// The first chunk waits longer than `timeout`, as [`deploy_image_blocking`]'s does, for the
/// target's deploy window to clear.
///
/// # Errors
/// [`TransportError::Refused`] if the target does not implement the op, [`TransportError::Closed`]
/// if a chunk goes unacked past its wait; otherwise a carrier [`TransportError`].
///
/// A target REJECTING a chunk is not among them: it is [`TransferAck::Rejected`], and it carries
/// which chunk.
///
/// When `session_caps` has [`lamella_wire::Capabilities::DEPLOY_PREFIX_CRC`], each acknowledgement is
/// compared as [`deploy_image_blocking`] compares one, and the first that differs is
/// [`TransferAck::Mismatched`]. Pass [`lamella_wire::Negotiated::caps`].
///
/// A bundle larger than the target's deploy window is refused before any of it is sent, as
/// [`deploy_image_blocking`] refuses an image: [`TransferAck::TooLarge`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn deploy_bundle_blocking(
    transport: &mut impl Transport,
    seq: u16,
    bundle: &[u8],
    chunk_len: usize,
    timeout: Duration,
    session_caps: lamella_wire::Capabilities,
) -> Result<TransferAck, TransportError> {
    deploy_bundle_reporting(transport, seq, bundle, chunk_len, timeout, session_caps, &mut |_| {})
}

/// [`deploy_bundle_blocking`], telling `report` what [`deploy_image_reporting`] tells its caller: the
/// longer wait of the first chunk, before it begins, and each acknowledged chunk, by how many of the
/// bundle's bytes the target holds.
///
/// # Errors
/// As [`deploy_bundle_blocking`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
fn deploy_bundle_reporting(
    transport: &mut impl Transport,
    seq: u16,
    bundle: &[u8],
    chunk_len: usize,
    timeout: Duration,
    session_caps: lamella_wire::Capabilities,
    report: &mut dyn FnMut(DeployProgress),
) -> Result<TransferAck, TransportError> {
    let window = match window_before_deploy(transport, seq, bundle.len(), timeout) {
        Ok(window) => window,
        Err(refused) => return Ok(refused),
    };
    let first_wait = timeout.saturating_add(first_chunk_allowance(window));
    let compare = session_caps.has(lamella_wire::Capabilities::DEPLOY_PREFIX_CRC);
    let mut chunks = BundleChunks::new(bundle, chunk_len);
    let mut index = 0usize;
    let mut held = 0usize;
    while let Some(chunk) = chunks.next() {
        send_bundle_chunk(transport, seq, &chunk)?;
        let expected = compare.then(|| chunks.prefix_crc());
        let wait = if index == 0 { first_wait } else { timeout };
        if index == 0 && first_wait > timeout {
            report(DeployProgress::Clearing { wait, expected: expected_clear(window) });
        }
        let outcome = await_transfer_ack(transport, seq, index, expected, wait)?;
        if outcome != TransferAck::Accepted {
            return Ok(outcome);
        }
        held += chunk.len().saturating_sub(8);
        report(DeployProgress::Acknowledged(held));
        index += 1;
    }
    Ok(TransferAck::Accepted)
}

/// The content checksum a board that runs Python reports for the bundle it stores, verified against
/// the bundle's bytes: the CRC-32 of those bytes ([`lamella_wire::crc32`]), widened to the field's 64
/// bits. Compare it with [`deploy_status_blocking`]'s to skip sending a bundle the board already holds.
#[must_use]
pub fn bundle_checksum(bundle: &[u8]) -> u64 {
    u64::from(lamella_wire::crc32::update(0, bundle))
}

/// Host driver, blocking: query the deployed artifact's content checksum -- `Some(checksum)` when
/// the target holds one it has VERIFIED, `None` otherwise. Compare it to a freshly-baked image's
/// [`lamella_runner::baked_image_checksum`] to SKIP re-deploying an image the target already holds
/// (content-addressed deploy -- the phone-style "already installed, just run it").
///
/// The reply distinguishes five states -- nothing there, verified, present but unverifiable, a
/// different runtime's artifact, a different partition layout -- and this reduces four of them to
/// `None`. That reduction is right for the question this function asks, because every one of the
/// four is a case where the caller should deploy; a caller that wants to say WHY reads the reply.
///
/// # Errors
/// [`TransportError::Refused`] when the target does not implement the question, at once;
/// [`TransportError::Closed`] on timeout; otherwise a carrier [`TransportError`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn deployed_status_blocking(
    transport: &mut impl Transport,
    seq: u16,
    timeout: Duration,
) -> Result<Option<u64>, TransportError> {
    deploy_status_blocking(transport, seq, timeout).map(|status| status.checksum)
}

/// What a target said when asked what is deployed: the verified image's checksum, and how large its
/// deploy window is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeployStatus {
    /// The content checksum of an image the target holds and has VERIFIED; `None` otherwise, as
    /// [`deployed_status_blocking`] reduces it.
    pub checksum: Option<u64>,
    /// How many bytes a deploy may write, or `None` when the target did not say -- a firmware from
    /// before the field. `None` is an unknown window, never a window of zero.
    pub window: Option<u32>,
}

/// Host driver, blocking: ask what is deployed, as [`deployed_status_blocking`] does, and read the
/// target's deploy window from the same answer.
///
/// # Errors
/// [`TransportError::Refused`] when the target does not implement the question, at once;
/// [`TransportError::Closed`] on timeout; otherwise a carrier [`TransportError`].
pub fn deploy_status_blocking(
    transport: &mut impl Transport,
    seq: u16,
    timeout: Duration,
) -> Result<DeployStatus, TransportError> {
    use lamella_wire::{Frame, msg};
    transport.send(deploy::DEPLOY_STATUS, seq, &[])?;
    let answered = await_answer(transport, timeout, |_| Ok(()), |_, Frame { msg_type, seq: reply_seq, payload }| {
        if msg_type == msg::ERROR && reply_seq == seq {
            return Err(lamella_wire::error::refusal(&payload));
        }
        if msg_type != deploy::DEPLOY_STATUS_RESULT || reply_seq != seq {
            return Ok(None);
        }
        let verified = payload.first().copied() == Some(deploy::deploy_state::VERIFIED);
        let checksum = payload
            .get(2..10)
            .filter(|_| verified)
            .map(|bytes| u64::from_le_bytes(bytes.try_into().unwrap_or_default()));
        let window = payload.get(10..14).map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap_or_default()));
        Ok(Some(DeployStatus { checksum, window }))
    })?;
    answered.ok_or(TransportError::Closed)
}

/// What a deploy asks before it sends anything: the target's deploy window, in bytes, or `None`
/// when it does not say; or the refusal of an artifact `len` bytes long that does not fit that
/// window, [`TransferAck::TooLarge`].
///
/// Asked under the deploy's own `seq`, so it costs a caller nothing to number: the answer is a
/// different message type from every chunk acknowledgement that follows. A target that does not
/// answer, or answers without a window, is deployed to as before -- an unknown window is not a
/// window of zero.
fn window_before_deploy(
    transport: &mut impl Transport,
    seq: u16,
    len: usize,
    timeout: Duration,
) -> Result<Option<usize>, TransferAck> {
    if len == 0 {
        return Ok(None);
    }
    let asked = deploy_status_blocking(transport, seq, timeout);
    let Some(window) = asked.ok().and_then(|status| status.window) else {
        return Ok(None);
    };
    let window = usize::try_from(window).unwrap_or(usize::MAX);
    if len > window { Err(TransferAck::TooLarge { image: len, window }) } else { Ok(Some(window)) }
}

/// How long a target may take, for each mebibyte of its deploy window, to clear that window before
/// it writes a deploy's first chunk.
///
/// A target's deploy serve erases whatever an earlier program left in the window when the first
/// chunk arrives, and answers that chunk only once the erase is done, so on a board whose window
/// holds much the first acknowledgement comes long after any other. Every later chunk is given only
/// the deploy's own wait.
const FIRST_CHUNK_CLEAR_PER_MIB: Duration = Duration::from_millis(11_500);

/// What a deploy's first chunk is given besides the deploy's own wait: the time a deploy window of
/// `window` bytes may take to clear, at [`FIRST_CHUNK_CLEAR_PER_MIB`]; nothing for a window the
/// target did not report.
///
/// A target that stops answering altogether is not waited on for it: a carrier that fails, as a
/// board's own USB does when it is unplugged, ends the wait at once.
fn first_chunk_allowance(window: Option<usize>) -> Duration {
    window.map_or(Duration::ZERO, |window| at_rate(window, FIRST_CHUNK_CLEAR_PER_MIB))
}

/// How long a target takes, for each mebibyte of a deploy window that holds data, to clear it, as
/// a host expects the clear to take: [`FIRST_CHUNK_CLEAR_PER_MIB`], what a host allows, is about
/// three times this.
const CLEAR_EXPECTED_PER_MIB: Duration = Duration::from_millis(3_800);

/// How long a deploy window of `window` bytes is expected to take to clear, at
/// [`CLEAR_EXPECTED_PER_MIB`]; nothing for a window the target did not report.
fn expected_clear(window: Option<usize>) -> Duration {
    window.map_or(Duration::ZERO, |window| at_rate(window, CLEAR_EXPECTED_PER_MIB))
}

/// How long `window` bytes take at `per_mib` for each mebibyte.
fn at_rate(window: usize, per_mib: Duration) -> Duration {
    let micros = (window as u128).saturating_mul(per_mib.as_micros()) / (1 << 20);
    Duration::from_micros(u64::try_from(micros).unwrap_or(u64::MAX))
}

/// What [`abort_blocking`] found the target doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aborted {
    /// Nothing was executing: the target answered from its serve loop.
    NothingWasRunning,
    /// A program was executing, and the target stopped it.
    StoppedAProgram,
}

/// Host driver, blocking: bring the target back to its serve loop by ABORTing whatever it is
/// executing, and wait until it says it is there.
///
/// **This is how a host gets a board it did not leave in a known state.** A program the board is
/// running -- one a debugger disconnected from without stopping, as VS Code's detach does -- keeps
/// running, and a running target answers only the few requests a run can act on: a `HELLO`, and not
/// a deploy's questions. A host that goes straight to deploying waits out its timeout and reports
/// the link, which is the wrong thing to look at.
///
/// The target answers an `ABORT` on every path, so the host does not have to know the state first:
/// a board with nothing running acknowledges from its serve loop ([`exec::ack::IDLE`]), and any
/// execution, running or halted, stops and reports [`debug::reason::ABORTED`] at the abort's own
/// `seq`. What a stopped program was still sending is skipped: it is being replaced.
///
/// # Errors
/// [`TransportError::Refused`] at once when the target refuses the op by name -- a firmware that
/// carries no debugger; [`TransportError::Closed`] when neither answer arrives within `timeout`;
/// otherwise a carrier [`TransportError`].
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn abort_blocking(
    transport: &mut impl Transport,
    seq: u16,
    timeout: Duration,
) -> Result<Aborted, TransportError> {
    transport.send(debug::ABORT, seq, &[])?;
    let answered = await_answer(transport, timeout, |_| Ok(()), |_, frame| {
        if frame.seq != seq {
            return Ok(None);
        }
        match (frame.msg_type, frame.payload.first().copied()) {
            (exec::EXEC_ACK, Some(exec::ack::IDLE)) => Ok(Some(Aborted::NothingWasRunning)),
            (debug::EVT_STOPPED, Some(debug::reason::ABORTED)) => Ok(Some(Aborted::StoppedAProgram)),
            (lamella_wire::msg::ERROR, _) => Err(lamella_wire::error::refusal(&frame.payload)),
            _ => Ok(None),
        }
    })?;
    answered.ok_or(TransportError::Closed)
}

/// Host driver: pull the target's full resident-profile manifest: the identity, the resident
/// library's capability-symbol bitmap, the profile name, and the complete listing of runtime seams
/// the target registers. Ask only when the `HELLO_ACK` identity's hash misses the host's manifest
/// cache -- a KNOWN board costs no extra round trip at all.
///
/// The reply is CHUNKED, `offset, total, bytes` like every other transfer, which is what makes the
/// manifest's own promise of an unconstrained profile description true rather than aspirational: one
/// frame's length field caps at 65,535 bytes, and the manifest grows with the seam count and with
/// each resident runtime a board carries. Chunks are reassembled here; a chunk arriving out of order
/// re-requests from the point already held rather than restarting, which is what the request's
/// offset is for.
///
/// # Errors
/// [`TransportError::Closed`] on timeout or an undecodable manifest; otherwise a carrier error.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn profile_manifest_blocking(
    transport: &mut impl Transport,
    seq: u16,
    timeout: Duration,
) -> Result<lamella_wire::ProfileManifest, TransportError> {
    use lamella_runner::profile;
    use lamella_wire::{Frame, ProfileManifest};
    let mut held: Vec<u8> = Vec::new();
    transport.send(profile::PROFILE_GET, seq, &0u32.to_le_bytes())?;
    let answered = await_answer(transport, timeout, |_| Ok(()), |transport, Frame { msg_type, seq: reply_seq, payload }| {
        if msg_type != profile::PROFILE_MANIFEST || reply_seq != seq || payload.len() < 8 {
            return Ok(None);
        }
        let offset = u32::from_le_bytes(payload[0..4].try_into().unwrap_or_default()) as usize;
        let total = u32::from_le_bytes(payload[4..8].try_into().unwrap_or_default()) as usize;
        if offset != held.len() {
            transport.send(profile::PROFILE_GET, seq, &(held.len() as u32).to_le_bytes())?;
            return Ok(None);
        }
        held.extend_from_slice(&payload[8..]);
        if held.len() < total {
            return Ok(None);
        }
        ProfileManifest::decode(&held).ok_or(TransportError::Closed).map(Some)
    })?;
    answered.ok_or(TransportError::Closed)
}

/// Host driver: tell the target to start its DEPLOYED artifact now, so deploy-then-run needs no
/// debug probe.
///
/// The target acknowledges before anything the start implies, so a host can tell an accepted start
/// from a target that simply stopped answering. Do not follow it with a `HELLO` -- that is a
/// separate question and asking it is not free.
///
/// # Errors
/// A carrier [`TransportError`] if the command could not be sent.
#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
pub fn send_deploy_run(transport: &mut impl Transport, seq: u16) -> Result<(), TransportError> {
    transport.send(exec::EXEC, seq, &[exec::exec_source::DEPLOYED, 0])
}

/// Why [`start_execution`] did not start anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartFailure {
    /// The target answered with an [`exec::EXEC_ACK`] that is not a start: the code it gave (see
    /// [`exec::ack`]), or `None` when the acknowledgement carried no code.
    ///
    /// Nothing is executing, so no stop follows.
    Refused(Option<u8>),
    /// No acknowledgement arrived before the wait ran out.
    ///
    /// The target may still have started: an acknowledgement lost on the way looks the same from
    /// here.
    NoAnswer,
    /// The carrier failed, or the target refused the command itself by answering
    /// [`lamella_wire::msg::ERROR`] ([`TransportError::Refused`]).
    Transport(TransportError),
}

impl core::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Refused(code) => f.write_str(&describe_start_refusal(*code)),
            Self::NoAnswer => f.write_str("the target did not acknowledge the start"),
            Self::Transport(TransportError::Refused { reason, .. }) => {
                write!(f, "the target refused the start command: {}", describe_refusal(*reason))
            }
            Self::Transport(error) => {
                write!(f, "the start was not acknowledged: {}", link_failure(*error))
            }
        }
    }
}

impl std::error::Error for StartFailure {}

/// Host driver, blocking: send an [`exec::EXEC`] for `source` with `flags`, and wait for the target to
/// acknowledge it.
///
/// It returns when the answer arrives, so a refused start is reported as soon as the target gives its
/// reason rather than after a wait for a stop that never comes. `Ok` means the execution began --
/// [`exec::ack::STARTED`], or [`exec::ack::RUNNING`] -- and how it ends arrives later as
/// [`debug::EVT_STOPPED`] at the same `seq`.
///
/// Frames answering other requests are skipped. Polling stops at the acknowledgement, so whatever the
/// execution sends after it is left for the caller to read.
///
/// # Errors
/// [`StartFailure::Refused`] with the code the target gave; [`StartFailure::NoAnswer`] when no
/// acknowledgement arrives within `timeout`; [`StartFailure::Transport`] for a carrier error, or with
/// [`TransportError::Refused`] when the target answers `ERROR`.
pub fn start_execution(
    transport: &mut impl Transport,
    seq: u16,
    source: u8,
    flags: u8,
    timeout: Duration,
) -> Result<(), StartFailure> {
    transport.send(exec::EXEC, seq, &[source, flags]).map_err(StartFailure::Transport)?;
    let answered = await_answer(transport, timeout, |_| Ok(()), |_, frame| {
        if frame.seq != seq {
            return Ok(None);
        }
        if frame.msg_type == exec::EXEC_ACK {
            return Ok(Some(match frame.payload.first().copied() {
                Some(exec::ack::STARTED | exec::ack::RUNNING) => Ok(()),
                code => Err(StartFailure::Refused(code)),
            }));
        }
        if frame.msg_type == lamella_wire::msg::ERROR {
            return Err(lamella_wire::error::refusal(&frame.payload));
        }
        Ok(None)
    })
    .map_err(StartFailure::Transport)?;
    answered.unwrap_or(Err(StartFailure::NoAnswer))
}

/// The sentence saying why the board did not start a program, from the code its
/// [`exec::EXEC_ACK`] gave, or `None` when the acknowledgment carried no code.
pub(crate) fn describe_start_refusal(code: Option<u8>) -> String {
    let why = match code {
        Some(exec::ack::NOTHING_TO_RUN) => "it holds no program to start".to_string(),
        Some(exec::ack::HALTED_UNSUPPORTED) => {
            "its firmware cannot start a program paused for the debugger".to_string()
        }
        Some(exec::ack::NO_SUCH_SOURCE) => "it cannot run a program from where it was asked to".to_string(),
        Some(exec::ack::IDLE) => "it answered that no program is running".to_string(),
        Some(other) => format!("it answered with a code ({other}) this version of Lamella does not know"),
        None => "its answer gave no reason".to_string(),
    };
    format!("the board did not start the program: {why}")
}

#[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
fn await_result(
    transport: &mut impl Transport,
    seq: u16,
    timeout: Duration,
) -> Result<RunResult, TransportError> {
    let mut run = RunCollector::new(seq);
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if run.poll(transport)? {
            return run.finish().ok_or(TransportError::Closed);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Err(TransportError::Closed)
}

#[cfg(all(test, feature = "usb"))]
mod link_failure_tests {
    use super::{OpenFailure, TransportError, link_failure, open_failure};

    /// **EACH FIRMWARE'S STRING, AS IT SAYS IT:** a board's name where it names one, and nothing where it
    /// names a chip's family. A name no tool has heard of is a name all the same, so an older tool shows a
    /// newer board.
    #[test]
    fn a_links_product_string_names_a_board_and_a_chips_family_names_none() {
        for (product, board) in [
            ("Lamella Link (Raspberry Pi Pico 2)", "Raspberry Pi Pico 2"),
            ("Lamella Link (Raspberry Pi Pico 2 W)", "Raspberry Pi Pico 2 W"),
            ("Lamella Link (Pimoroni Pico Plus 2)", "Pimoroni Pico Plus 2"),
            ("Lamella Link (Pimoroni Pico Plus 2 W)", "Pimoroni Pico Plus 2 W"),
            ("Lamella Link (Raspberry Pi Pico)", "Raspberry Pi Pico"),
            ("Lamella Link (ATSAMW25 Xplained Pro)", "ATSAMW25 Xplained Pro"),
            ("Lamella Link (SAM4S Xplained Pro, bank B)", "SAM4S Xplained Pro, bank B"),
            ("Lamella Link (A Board Nobody Here Has Heard Of)", "A Board Nobody Here Has Heard Of"),
        ] {
            assert_eq!(super::board_named_by_link(product), Some(board), "{product}");
        }
        for product in [
            "Lamella Link ()",
            "Lamella Link",
            "Lamella Link (Raspberry Pi Pico 2",
            "Debug Probe (CMSIS-DAP)",
            "",
        ] {
            assert_eq!(super::board_named_by_link(product), None, "{product}");
        }
    }

    /// **NO READER IS SHOWN AN ERROR'S TYPE.** Every failure of a link reads as words, and none of them is
    /// the name of a variant.
    #[test]
    fn a_link_failure_reads_as_words_and_never_as_its_type() {
        for error in [
            TransportError::Closed,
            TransportError::Carrier,
            TransportError::Stalled,
            TransportError::PayloadTooLarge,
            TransportError::Refused { reason: lamella_wire::error::SESSION_HELD, msg_type: 0, holder: None },
            TransportError::MalformedReply { msg_type: 0x21 },
            TransportError::VersionMismatch { target_min: 9, target_max: 9 },
        ] {
            let name = format!("{error:?}");
            let name = name.split([' ', '{']).next().unwrap();
            for said in [link_failure(error), open_failure(error)] {
                assert!(!said.contains(name), "{name}: {said}");
                assert!(said.contains(' '), "{name}: {said}");
            }
        }
        assert_eq!(link_failure(TransportError::Stalled), "it stopped taking data");
        assert_eq!(open_failure(TransportError::Carrier), "it is not attached, or another program holds it");
    }

    /// A board that opened is not told it is not attached, and one that answered is told what it lacks.
    #[cfg(feature = "debug-backend")]
    #[test]
    fn a_failure_after_the_open_says_it_opened() {
        assert_eq!(
            open_failure(super::failed_after_the_open(TransportError::Carrier)),
            format!("it opened, and then {}", link_failure(TransportError::Carrier))
        );
        assert_eq!(open_failure(super::cannot_debug()), "it answered, and its firmware offers no debugging");
    }

    /// **WHAT THE OS SAID REACHES THE PERSON.** A board that is there and refuses to open is not "not
    /// attached": on Linux with no udev rule that sentence sends everyone who is not root to the cable.
    /// The sentence around this ends with its own full stop.
    #[test]
    fn a_links_open_says_what_the_os_said() {
        let refused = OpenFailure {
            error: TransportError::Carrier,
            why: Some("USB error: open /dev/bus/usb/001/003: permission denied. Linux gives a USB device to the root user until a udev rule grants it to you, and Lamella does not install one yet.".to_owned()),
        };
        let said = open_failure(refused);
        assert!(said.contains("permission denied") && said.contains("udev rule"), "{said}");
        assert!(!said.contains("not attached") && !said.ends_with('.'), "{said}");
        assert_eq!(TransportError::from(OpenFailure::from(TransportError::Carrier)), TransportError::Carrier);
    }

    #[cfg(feature = "usb")]
    #[test]
    fn only_a_device_that_is_not_there_is_told_it_is_not_attached() {
        let absent = super::usb_open_failure(lamella_usbbulk::Error::NotFound);
        assert_eq!(open_failure(absent), "it is not attached, or another program holds it");
        let refused = super::usb_open_failure(lamella_usbbulk::Error::Os("Access is denied. (os error 5)".to_owned()));
        assert_eq!(refused.error, TransportError::Carrier);
        assert_eq!(open_failure(refused), "USB error: Access is denied. (os error 5). Another program may hold it");
        for says in [
            "open /dev/bus/usb/001/003: permission denied. Linux gives a USB device to the root user until a udev rule grants it to you.",
            "macOS refused access; close apps using the device, reconnect it, and allow the accessory if macOS asks (USBInterfaceOpen: 0xe00002c1)",
            "USBDeviceOpen: another program holds it",
        ] {
            let said = open_failure(super::usb_open_failure(lamella_usbbulk::Error::Os(says.to_owned())));
            assert!(!said.contains("may hold it") && said.contains(says.trim_end_matches('.')), "{said}");
        }
    }
}

#[cfg(all(test, feature = "usb"))]
mod bulk_read_tests {
    use super::{TransportError, bulk_read_bytes};
    use lamella_usbbulk::Error;

    /// A read that delivered bytes delivers them.
    #[test]
    fn a_read_delivers_its_bytes() {
        assert_eq!(bulk_read_bytes(Ok(64)), Ok(64));
    }

    /// **A RUNNING PROGRAM MAY BE SILENT.** A read that timed out is no bytes and no failure, so a
    /// deploy waiting on a flash erase, or a program that prints and then waits, keeps its session.
    #[test]
    fn a_read_that_timed_out_keeps_the_session() {
        assert_eq!(bulk_read_bytes(Err(Error::Timeout)), Ok(0));
    }

    /// **A BOARD THAT HAS GONE AWAY ENDS THE SESSION AT ONCE.** Every failure but a timeout does.
    #[test]
    fn any_other_failure_ends_the_session() {
        for failure in [Error::Os("ReadPipeTO returned 0xe00002c0".to_owned()), Error::NotFound, Error::Unsupported] {
            assert_eq!(bulk_read_bytes(Err(failure)), Err(TransportError::Carrier));
        }
    }

    /// **A WRITE THAT TIMED OUT IS A BOARD NOT READING, AND NOT ONE THAT WENT AWAY.**
    #[test]
    fn a_write_that_timed_out_is_a_board_not_taking_data() {
        assert_eq!(super::bulk_write_failure(Error::Timeout), TransportError::Stalled);
        assert_eq!(super::bulk_write_failure(Error::Os("gone".to_owned())), TransportError::Carrier);
    }
}

#[cfg(all(test, feature = "usb"))]
mod usb_target_tests {
    use super::parse_usb_target;

    #[test]
    fn bare_usb_is_the_link_ids_first_board() {
        assert_eq!(parse_usb_target("usb"), (0x39e9, 0x0001, None));
    }

    #[test]
    fn id_pair_and_optional_serial() {
        assert_eq!(parse_usb_target("usb:39e9:0001"), (0x39e9, 0x0001, None));
        assert_eq!(
            parse_usb_target("usb:39e9:0001:E463"),
            (0x39e9, 0x0001, Some("E463".to_string()))
        );
    }

    #[test]
    fn lone_token_is_always_a_serial() {
        assert_eq!(parse_usb_target("usb:BOARD-0001"), (0x39e9, 0x0001, Some("BOARD-0001".into())));
        assert_eq!(parse_usb_target("usb:E46341"), (0x39e9, 0x0001, Some("E46341".into())));
        assert_eq!(parse_usb_target("usb:7B53"), (0x39e9, 0x0001, Some("7B53".into())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    use lamella_wire::MemTransport;

    /// A port's two control lines, which keep every state they are left in.
    #[cfg(feature = "serial")]
    struct LineStates {
        rts: bool,
        dtr: bool,
        /// Each state after a change, as `(rts, dtr)`, in order.
        left_in: Vec<(bool, bool)>,
    }

    #[cfg(feature = "serial")]
    impl ControlLines for LineStates {
        fn set_dtr(&mut self, on: bool) -> Result<(), lamella_serial_port::Error> {
            self.dtr = on;
            self.left_in.push((self.rts, self.dtr));
            Ok(())
        }

        fn set_rts(&mut self, on: bool) -> Result<(), lamella_serial_port::Error> {
            self.rts = on;
            self.left_in.push((self.rts, self.dtr));
            Ok(())
        }
    }

    /// **CLEARING THE LINES NEVER LEAVES RTS ASSERTED WITH DTR CLEAR, THE STATE IN WHICH AN ESPRESSIF
    /// CHIP's OWN USB-SERIAL-JTAG CONTROLLER RESETS THE CHIP** (ESP32-C6 Technical Reference Manual,
    /// Table 32.3-2: RTS 1 with DTR 0 resets the chip, both asserted is no action).
    ///
    /// Linux and macOS assert both lines as a port opens, before a program can clear them, and Windows
    /// opens a port with both clear. From both asserted, clearing DTR first passes through the reset;
    /// clearing RTS first passes through RTS clear with DTR asserted, which only sets the download
    /// flag, and both clear then clears it again without a reset.
    #[cfg(feature = "serial")]
    #[test]
    fn clearing_the_lines_never_passes_through_the_state_that_resets_an_espressif_chip() {
        for (rts, dtr) in [(true, true), (false, false)] {
            let mut lines = LineStates { rts, dtr, left_in: Vec::new() };
            clear_control_lines(&mut lines);
            assert!(
                !lines.left_in.contains(&(true, false)),
                "from RTS {rts} and DTR {dtr}, the lines were left with RTS asserted and DTR clear, which \
                 resets the chip: {:?}",
                lines.left_in
            );
            assert_eq!((lines.rts, lines.dtr), (false, false), "from RTS {rts} and DTR {dtr}, both lines end clear");
        }
    }

    /// **A RESIDENT RUNTIME IS NAMED BY THE LANGUAGE IT RUNS AND THE IMAGE FORMAT IT LOADS**, and only
    /// the C# runtime's line gives a library, which no other runtime carries.
    #[test]
    fn a_resident_runtime_is_named_by_its_language_and_its_image_format() {
        use lamella_wire::image_format::{LOADS_NONE, PRE_RELEASE};
        use lamella_wire::msg::tier;
        let surface = |tier: u8| lamella_wire::Surface { tier, abi: 3, lib_version: [1, 2, 3, 4], ..lamella_wire::Surface::default() };
        let stating = |tier: u8, formats: Option<Vec<u16>>| lamella_wire::Negotiated {
            version: lamella_wire::PROTOCOL_VERSION,
            caps: lamella_wire::Capabilities(0),
            target_caps: lamella_wire::Capabilities(0),
            identity: lamella_wire::TargetIdentity::default().with_surface(surface(tier)),
            max_inbound_payload: None,
            image_formats: formats,
        };
        let said = |tier: u8, formats: Option<Vec<u16>>| describe_runtime(&stating(tier, formats), &surface(tier));
        assert_eq!(said(tier::PYTHON, Some(vec![PRE_RELEASE | 1])), "Python, image format 0x8001 (pre-release 1)");
        assert_eq!(
            said(tier::CIL, None),
            "C#, abi 3 hash 0x0000000000000000 library 1.2.3.4 build 0.0.0.0",
            "a board that states no format is given none"
        );
        assert_eq!(
            said(tier::CIL, Some(vec![2])),
            "C#, abi 3 hash 0x0000000000000000 library 1.2.3.4 build 0.0.0.0, image format 0x0002"
        );
        assert_eq!(said(tier::ECMASCRIPT, Some(vec![LOADS_NONE])), "JavaScript, loads no image");
        assert_eq!(said(tier::NATIVE, None), "native code");
        assert_eq!(said(9, None), "tier 9", "a runtime this tool does not know is named by its number");
    }

    /// A board running a program the way a resumed debug session runs one -- the runner's mid-run
    /// `service_wire`: it drops every request but a few, and stops on an `ABORT`, answering with the
    /// stop at the abort's own sequence number. Once stopped, its serve loop answers everything, an
    /// `ABORT` with nothing to abort included.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    struct RunningBoard {
        running: bool,
        replies: std::collections::VecDeque<Frame>,
    }

    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    impl Transport for RunningBoard {
        fn send(&mut self, msg_type: u8, seq: u16, _payload: &[u8]) -> Result<(), TransportError> {
            let mut answer = |msg_type, seq, payload: Vec<u8>| {
                self.replies.push_back(Frame { msg_type, seq, payload });
            };
            match (self.running, msg_type) {
                (true, debug::ABORT) => {
                    answer(debug::EVT_OUTPUT, 0, vec![debug::output::STDOUT, 0, b'x']);
                    answer(debug::EVT_STOPPED, seq, vec![debug::reason::ABORTED, 0, 0, 0, 0, 0, 0, 0, 0]);
                    self.running = false;
                }
                (true, _) => {}
                (false, debug::ABORT) => answer(exec::EXEC_ACK, seq, vec![exec::ack::IDLE]),
                (false, deploy::DEPLOY_STATUS) => {
                    answer(deploy::DEPLOY_STATUS_RESULT, seq, vec![deploy::deploy_state::NONE, 0]);
                }
                (false, _) => {}
            }
            Ok(())
        }

        fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
            Ok(self.replies.pop_front())
        }
    }

    /// **A deploy takes back a board that is still running a program.** A debugger that disconnects
    /// without stopping the program leaves it running, as VS Code's detach expects, and such a board
    /// drops the deploy's own questions.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn a_deploy_takes_back_a_board_that_is_running_a_program() {
        let patience = Duration::from_millis(300);
        let mut board = RunningBoard { running: true, replies: Default::default() };
        assert_eq!(abort_blocking(&mut board, 7, patience), Ok(Aborted::StoppedAProgram));
        assert_eq!(
            deployed_status_blocking(&mut board, 8, patience),
            Ok(None),
            "once the program is stopped, the board answers what it holds"
        );
        assert_eq!(abort_blocking(&mut board, 9, patience), Ok(Aborted::NothingWasRunning));
        let mut silent = MemTransport::new();
        assert_eq!(abort_blocking(&mut silent, 10, patience), Err(TransportError::Closed));
    }

    /// A board with a deploy window, answering as a serve loop does. Asked what it holds, it holds
    /// nothing, and it adds its window's length when `window` is set -- a firmware from before that
    /// field existed leaves it off. A chunk of an artifact larger than the window is refused as a
    /// failed write, which is what every firmware answered before it could say "out of range".
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    struct WindowedBoard {
        window: Option<u32>,
        chunks_received: usize,
        replies: std::collections::VecDeque<Frame>,
    }

    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    impl WindowedBoard {
        fn new(window: Option<u32>) -> Self {
            Self { window, chunks_received: 0, replies: Default::default() }
        }
    }

    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    impl Transport for WindowedBoard {
        fn send(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), TransportError> {
            use lamella_wire::msg::xfer;
            match msg_type {
                deploy::DEPLOY_STATUS => {
                    let mut status = vec![deploy::deploy_state::NONE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                    if let Some(window) = self.window {
                        status.extend_from_slice(&window.to_le_bytes());
                    }
                    self.replies.push_back(Frame { msg_type: deploy::DEPLOY_STATUS_RESULT, seq, payload: status });
                }
                deploy::DEPLOY_IMAGE | deploy::DEPLOY_BUNDLE => {
                    self.chunks_received += 1;
                    let total = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                    let fits = self.window.is_none_or(|window| total <= window);
                    let status = if fits { xfer::MATCHED } else { xfer::WRITE_FAILED };
                    self.replies.push_back(Frame { msg_type: deploy::XFER_RESULT, seq, payload: vec![status, 0, 0, 0, 0] });
                }
                _ => {}
            }
            Ok(())
        }

        fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
            Ok(self.replies.pop_front())
        }
    }

    /// **An image larger than the board's deploy window is refused before a byte of it is sent**, and
    /// the refusal carries both sizes so the host can say which is which.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn an_image_larger_than_the_window_is_refused_before_a_byte_is_sent() {
        let mut board = WindowedBoard::new(Some(4096));
        let image = vec![0x5A; 8192];
        let ack = deploy_image_blocking(&mut board, 3, &image, 1024, Duration::from_millis(300), lamella_wire::Capabilities(0));
        assert_eq!(ack, Ok(TransferAck::TooLarge { image: 8192, window: 4096 }));
        assert_eq!(board.chunks_received, 0, "and not one chunk crossed");
        assert_eq!(
            image_too_large(Some("BBC micro:bit v2"), 8192, 4096),
            "the image is 8192 bytes, 4096 more than the 4096-byte program area on the BBC \
             micro:bit v2, so nothing was sent"
        );
    }

    /// The same rule on the other chunked deploy: a Python bundle goes to the same window.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn a_bundle_larger_than_the_window_is_refused_before_a_byte_is_sent() {
        let mut board = WindowedBoard::new(Some(4096));
        let bundle = vec![0x5A; 8192];
        let ack = deploy_bundle_blocking(&mut board, 3, &bundle, 1024, Duration::from_millis(300), lamella_wire::Capabilities(0));
        assert_eq!(ack, Ok(TransferAck::TooLarge { image: 8192, window: 4096 }));
        assert_eq!(board.chunks_received, 0);
    }

    /// THE CONTROL, and the compatibility rule: a board that does not report its window -- every
    /// firmware from before the field -- is sent the image, because an unknown window is not a
    /// window of zero. And an image that fits a reported window is sent whole.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn an_image_is_sent_when_the_window_is_unknown_or_large_enough() {
        let image = vec![0x5A; 8192];
        for window in [None, Some(8192)] {
            let mut board = WindowedBoard::new(window);
            let ack = deploy_image_blocking(&mut board, 3, &image, 1024, Duration::from_millis(300), lamella_wire::Capabilities(0));
            assert_eq!(ack, Ok(TransferAck::Accepted), "window {window:?}");
            assert_eq!(board.chunks_received, 8, "window {window:?}: every chunk crossed");
        }
    }

    /// **Every deploy outcome has one sentence, and every host shows that sentence.** An image too
    /// large for the board reads as [`image_too_large`] says it, whichever answer revealed it, and
    /// no outcome is worded as another.
    #[test]
    fn every_deploy_outcome_has_one_sentence_and_a_too_large_image_reads_as_image_too_large() {
        let board = Some("BBC micro:bit v2");
        assert_eq!(
            TransferAck::TooLarge { image: 8192, window: 4096 }.describe(board),
            image_too_large(board, 8192, 4096)
        );
        assert_eq!(
            TransferAck::OutOfRange { chunk: 0 }.describe(board),
            "the image is too large for the BBC micro:bit v2: it reaches past its program area"
        );
        assert_eq!(
            TransferAck::Rejected { chunk: 3 }.describe(board),
            "the BBC micro:bit v2 could not store the image"
        );
        assert_eq!(
            TransferAck::Mismatched { chunk: 2, sent: 0x1234_5678, reported: 0x0BAD_F00D }.describe(None),
            "this board does not hold the image that was sent: what it stored differs from it"
        );
        assert_eq!(TransferAck::Accepted.describe(None), "this board accepted the whole image");
    }

    /// **A START THE BOARD REFUSED IS SAID IN WORDS**: each answer has its own sentence, and none names
    /// the protocol's code for it or calls the board a target.
    #[test]
    fn a_refused_start_says_why_in_words_and_never_the_protocols_name() {
        use crate::exec::ack;
        assert_eq!(
            describe_start_refusal(Some(ack::NOTHING_TO_RUN)),
            "the board did not start the program: it holds no program to start"
        );
        assert_eq!(
            describe_start_refusal(Some(200)),
            "the board did not start the program: it answered with a code (200) this version of \
             Lamella does not know"
        );
        for code in [
            Some(ack::NOTHING_TO_RUN),
            Some(ack::HALTED_UNSUPPORTED),
            Some(ack::NO_SUCH_SOURCE),
            Some(ack::IDLE),
            Some(200),
            None,
        ] {
            let why = describe_start_refusal(code);
            assert!(why.starts_with("the board did not start the program: "), "{why}");
            for word in ["NOTHING", "HALTED", "SOURCE", "IDLE", "target", "acknowledgement"] {
                assert!(!why.contains(word), "{why}");
            }
        }
    }

    /// **A REPLY THAT DOES NOT DECODE IS SAID WITHOUT ITS MESSAGE'S NUMBER**, which nobody can act on,
    /// and a board behind this tool is sent to current firmware in words.
    #[test]
    fn an_unreadable_reply_and_an_old_board_are_said_in_words() {
        assert_eq!(
            link_failure(TransportError::MalformedReply { msg_type: 0x21 }),
            "it answered in a form this version of Lamella cannot read"
        );
        let old = version_mismatch(5, 3, 4);
        assert!(old.contains("the BOARD is behind this tool -- flash it with current Lamella firmware"), "{old}");
        assert!(!old.contains("serve firmware"), "{old}");
    }

    /// **A board that does not report its window has each refusal read in its own words too**,
    /// through the real deploy loop: a range it refuses reads as an image too large for it, and a
    /// write it fails reads as that failed write. Neither reads as the other.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn a_refused_range_and_a_failed_write_each_read_in_their_own_words() {
        use lamella_wire::msg::xfer;
        let board = Some("BBC micro:bit v2");
        let image = vec![0x5A; 2048];
        let none = lamella_wire::Capabilities(0);
        let mut holds_nothing = vec![deploy::deploy_state::NONE, 0];
        holds_nothing.extend_from_slice(&0u64.to_le_bytes());
        let status = encode_frame(deploy::DEPLOY_STATUS_RESULT, 4, &holds_nothing).expect("a status frames");
        let answer = |code: u8| encode_frame(deploy::XFER_RESULT, 4, &[code, 0, 0, 0, 0]).expect("an ack frames");

        let mut transport = MemTransport::new();
        transport.feed(&status);
        transport.feed(&answer(xfer::RANGE_REJECTED));
        let ack = deploy_image_blocking(&mut transport, 4, &image, 1024, Duration::from_secs(5), none)
            .expect("the in-memory carrier never errors");
        assert_eq!(ack, TransferAck::OutOfRange { chunk: 0 });
        assert_eq!(
            ack.describe(board),
            "the image is too large for the BBC micro:bit v2: it reaches past its program area"
        );

        let mut transport = MemTransport::new();
        transport.feed(&status);
        transport.feed(&answer(xfer::MATCHED));
        transport.feed(&answer(xfer::WRITE_FAILED));
        let ack = deploy_image_blocking(&mut transport, 4, &image, 1024, Duration::from_secs(5), none)
            .expect("the in-memory carrier never errors");
        assert_eq!(ack, TransferAck::Rejected { chunk: 1 });
        assert_eq!(ack.describe(board), "the BBC micro:bit v2 could not store the image");
    }

    /// A TARGET THAT REFUSES THE VERSION IS REPORTED AS A VERSION REFUSAL, NOT AS A CLOSED LINK.
    ///
    /// This is the defect the variant was added for. `hello_blocking` decoded the `HELLO_NAK` and
    /// threw it away, returning `Closed` -- so the protocol's ONE deliberate incompatibility signal
    /// arrived at the user as *the link is closed*, which is the reading that sends somebody to
    /// check a cable that is fine.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn a_version_refusal_is_not_reported_as_a_closed_link() {
        use lamella_wire::{HelloNak, ProtocolRange, msg};

        let mut transport = MemTransport::new();
        let nak = HelloNak { target_range: ProtocolRange { min: 7, max: 9 } };
        let frame = lamella_wire::encode_frame(msg::HELLO_NAK, 0, &nak.encode()).expect("frames");
        transport.feed(&frame);

        let error = hello_blocking(
            &mut transport,
            0,
            lamella_wire::Capabilities(0),
            Duration::from_millis(200),
        )
        .expect_err("a NAK is not a session");

        match error {
            TransportError::VersionMismatch { target_min, target_max } => {
                assert_eq!((target_min, target_max), (7, 9), "the target's own range survives");
            }
            other => panic!("a version refusal must not arrive as {other:?}"),
        }
    }

    /// A HELD TARGET ARRIVES NAMING WHO HOLDS IT, AND THE HOLDER IS NOT REPORTED AS A MESSAGE TYPE.
    ///
    /// `SESSION_HELD` and `UNKNOWN_MESSAGE_TYPE` put DIFFERENT things in the same payload byte, so
    /// there are two ways to get this wrong and this asserts against both at once. Reading byte 1
    /// as a message type renders "somebody has this board on a cable" as a type code the host never
    /// sent; reading it with the message-type accessor -- which matches only an
    /// `UNKNOWN_MESSAGE_TYPE` payload -- yields nothing, and the refusal whose whole purpose is to
    /// be actionable arrives naming nobody.
    ///
    /// The second is the one that hides: a dropped holder degrades the MESSAGE and nothing else, so
    /// every gate stays green and the tool prints its "declined to say" wording on a target that
    /// said.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn a_held_session_names_the_holding_carrier_and_does_not_report_it_as_a_message_type() {
        use lamella_wire::session::ChannelClass;
        use lamella_wire::{error, msg};

        let mut transport = MemTransport::new();
        let payload = error::session_held(ChannelClass::Physical as u8);
        let frame = lamella_wire::encode_frame(msg::ERROR, 0, &payload).expect("frames");
        transport.feed(&frame);

        let refusal = hello_blocking(
            &mut transport,
            0,
            lamella_wire::Capabilities(0),
            Duration::from_millis(200),
        )
        .expect_err("a refusal is not a session");

        match refusal {
            TransportError::Refused { reason, msg_type, holder } => {
                assert_eq!(reason, error::SESSION_HELD, "the reason byte survives");
                assert_eq!(
                    holder,
                    Some(ChannelClass::Physical as u8),
                    "the holding carrier's class must reach the caller: without it the tool can \
                     only say an unnamed carrier has the board"
                );
                assert_eq!(
                    msg_type, 0,
                    "the holder must NOT arrive as a message type -- byte 1 means a carrier class \
                     under this reason, and 0 is the sentinel for a refusal that named no type"
                );
            }
            other => panic!("a held session must not arrive as {other:?}"),
        }
    }

    /// AND THE SENTENCE NAMES THE DIRECTION, because that is what decides where a person goes next.
    ///
    /// Two version numbers on their own leave the reader to work out which end is behind, and the
    /// two answers send them to opposite places.
    ///
    #[test]
    fn the_version_sentence_says_which_end_has_to_move() {
        let behind = version_mismatch(3, 1, 1);
        assert!(behind.contains("BOARD is behind"), "got {behind}");
        assert!(behind.contains("flash it with current Lamella firmware"), "and says what to do: {behind}");
        assert!(behind.contains("version 1"), "a single version does not read as a range: {behind}");

        let ahead = version_mismatch(1, 4, 6);
        assert!(ahead.contains("TOOL is behind"), "got {ahead}");
        assert!(ahead.contains("update the tools"), "and says what to do: {ahead}");
        assert!(ahead.contains("versions 4 to 6"), "a real range reads as a range: {ahead}");

        for sentence in [&behind, &ahead] {
            assert!(sentence.contains("cable"), "must rule the cable out: {sentence}");
        }

        for sentence in [&behind, &ahead] {
            assert!(!sentence.contains("  "), "a doubled space reached the sentence: {sentence}");
        }
    }

    /// A NAK THAT DID NOT DECODE STILL PRODUCES A SENTENCE, AND IT DOES NOT INVENT A DIRECTION.
    ///
    /// `0` is not a protocol version, so it cannot be mistaken for a real range -- but a renderer
    /// comparing it numerically would confidently report the board as behind, which is a direction
    /// invented out of a decode failure.
    #[test]
    fn an_undecodable_refusal_does_not_claim_to_know_which_end_is_behind() {
        let sentence = version_mismatch(lamella_wire::PROTOCOL_VERSION, 0, 0);
        assert!(!sentence.contains("BOARD is behind"), "got {sentence}");
        assert!(!sentence.contains("TOOL is behind"), "got {sentence}");
        assert!(sentence.contains("did not decode"), "and says what happened: {sentence}");
        assert!(!sentence.contains("  "), "a doubled space reached the sentence: {sentence}");
    }

    /// One accepted transfer ack, framed: `status | crc32`. Built here rather than spelled at each
    /// site so a test cannot come to disagree with the ladder about what acceptance looks like.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn xfer_ack(seq: u16) -> Vec<u8> {
        let mut payload = vec![lamella_wire::msg::xfer::MATCHED];
        payload.extend_from_slice(&0u32.to_le_bytes());
        encode_frame(deploy::XFER_RESULT, seq, &payload).expect("a 5-byte ack frames")
    }

    /// A target's answer to the question a deploy asks first: nothing deployed, and a deploy window
    /// of `window` bytes.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn holds_nothing_with_a_window_of(seq: u16, window: u32) -> Vec<u8> {
        let mut payload = vec![deploy::deploy_state::NONE, 0];
        payload.extend_from_slice(&0u64.to_le_bytes());
        payload.extend_from_slice(&window.to_le_bytes());
        encode_frame(deploy::DEPLOY_STATUS_RESULT, seq, &payload).expect("a 14-byte status frames")
    }

    /// THE HAZARD [`CHUNK_DATA_CAP`] EXISTS FOR.
    ///
    /// A `DEPLOY_IMAGE` payload carries 8 bytes of `(offset, total)` ahead of the image bytes, and
    /// those 8 bytes are what make 65536 -- round, and a legal multiple of the 512-byte flash page
    /// the doc asks for -- the value that goes over the wire's `u16` length field.
    ///
    /// **The alternative is silent corruption.** An `encode_frame` that dropped the tail and CRCed
    /// what was left would put something on the wire indistinguishable from a good frame: no short
    /// read to notice, no CRC failure to resynchronize on.
    ///
    /// So `encode_frame` REFUSES an over-long payload, and the mistake surfaces as a
    /// `TransportError::PayloadTooLarge` at the sender instead of a hole in the image at the
    /// receiver. **The cap is still exactly as necessary** -- it is what keeps a caller's
    /// `chunk-bytes` from reaching that refusal at all -- but it now bounds an ABORTED deploy rather
    /// than a silently corrupt one, which is the difference between a deploy that stops and a board
    /// that boots a broken image.
    #[test]
    fn an_oversized_chunk_is_refused_rather_than_silently_truncated() {
        let over = vec![0xA5u8; 8 + 65536];
        assert_eq!(
            lamella_wire::encode_frame(0x20, 1, &over),
            None,
            "an over-long chunk must be refused; truncating it produced a frame the target \
             could not tell from a good one"
        );

        let capped = vec![0xA5u8; 8 + CHUNK_DATA_CAP];
        let bytes = lamella_wire::encode_frame(0x20, 1, &capped).expect("a capped chunk frames");
        let mut reader = lamella_wire::FrameReader::new();
        reader.push(&bytes);
        let frame = reader.next_frame().expect("a capped chunk is a well-formed frame");
        assert_eq!(frame.payload.len(), capped.len(), "a capped chunk must cross whole");
        assert_eq!(CHUNK_DATA_CAP % 512, 0, "a chunk must still start on a 512-byte flash page");
    }

    /// **A 16 MB BOARD's FIRST CHUNK IS GIVEN THREE TIMES THE 53.5 s ITS WHOLE WINDOW TAKES TO
    /// CLEAR**: a Pimoroni Pico Plus 2's deploy window is 14,671,872 B, and every unit of it holding
    /// data delays the first acknowledgement that long. A window the target does not report adds
    /// nothing.
    #[test]
    fn the_first_chunk_is_given_three_times_the_clear_measured_on_a_16_mb_board() {
        let measured = Duration::from_millis(53_500);
        assert!(first_chunk_allowance(Some(14_671_872)) >= measured * 3);
        assert_eq!(first_chunk_allowance(None), Duration::ZERO);
        assert_eq!(first_chunk_allowance(Some(0)), Duration::ZERO);
    }

    /// **A DEPLOY CHUNK IS SIZED FOR ITS CARRIER**: 8 KiB where the carrier holds back what the
    /// target has not taken yet, 256 bytes on a serial line, and what the target advertised wherever
    /// it advertised, in whole 256-byte units.
    #[test]
    fn a_deploy_chunk_is_sized_for_its_carrier() {
        use lamella_wire::{Capabilities, HelloAck, TargetIdentity, host_finish};
        let session = |max_inbound_payload| {
            host_finish(
                &HelloAck { chosen: 1, caps: Capabilities(0), identity: TargetIdentity::default(), max_inbound_payload, image_formats: None },
                Capabilities(0),
            )
        };
        assert_eq!(deploy_chunk_len(&session(None), TargetKind::Usb), 8192);
        assert_eq!(deploy_chunk_len(&session(None), TargetKind::Tcp), 8192);
        assert_eq!(deploy_chunk_len(&session(None), TargetKind::Serial), 256);
        assert_eq!(
            deploy_chunk_len(&session(Some(4000)), TargetKind::Serial),
            3840,
            "what the target said it takes, less the chunk header, in whole 256-byte units"
        );
        assert_eq!(deploy_chunk_len(&session(Some(60_000)), TargetKind::Usb), 8192, "never above 8 KiB");
        assert_eq!(
            deploy_chunk_len(&session(Some(100)), TargetKind::Usb),
            128,
            "a target that under-declares is sent the floor's chunk, as a power of two"
        );
    }

    /// **A CHUNK TOO SHORT FOR A 256-BYTE PAGE IS A POWER OF TWO**, so each chunk starts on the write
    /// unit of every board whose unit is no larger. A 256-byte receive ring declares 246 bytes, which
    /// carries 238 of chunk, and a second chunk at offset 238 is on no 4-byte unit or larger.
    #[test]
    fn a_chunk_below_a_page_is_a_power_of_two() {
        use lamella_wire::{Capabilities, HelloAck, MIN_INBOUND_PAYLOAD, TargetIdentity, host_finish, max_payload_for_ring};
        let session = |declared: usize| {
            let ack = HelloAck {
                chosen: 1,
                caps: Capabilities(0),
                identity: TargetIdentity::default(),
                max_inbound_payload: None,
                image_formats: None,
            }
            .with_max_inbound_payload(declared);
            host_finish(&ack, Capabilities(0))
        };
        assert_eq!(deploy_chunk_len(&session(max_payload_for_ring(256)), TargetKind::Serial), 128, "a 256-byte ring");
        assert_eq!(deploy_chunk_len(&session(MIN_INBOUND_PAYLOAD), TargetKind::Usb), 128, "the floor");
        for declared in 0..=600 {
            let chunk = deploy_chunk_len(&session(declared), TargetKind::Serial);
            assert!(chunk <= session(declared).max_chunk_data(), "{declared}: {chunk} is more than the target takes");
            assert!(chunk % 256 == 0 || (chunk < 256 && chunk.is_power_of_two()), "{declared}: {chunk}");
        }
    }

    /// **A TARGET's IMAGE FORMATS DO NOT CHANGE WHAT IT IS SENT**: they ride after its carrier's
    /// limit, so a target states them only over a carrier that declared one, and a target whose
    /// carrier declared nothing is sent by what that carrier is, formats or no. Through the bytes
    /// of its acknowledgement, as a host reads them.
    #[test]
    fn a_target_stating_its_formats_is_sent_what_its_carrier_takes() {
        use lamella_wire::{
            Capabilities, Hello, HelloAck, PROTOCOL_VERSION, ProtocolRange, Surface, TargetIdentity, host_finish,
            image_format, msg, target_respond,
        };
        let identity = TargetIdentity::default().with_surface(Surface { tier: msg::tier::CIL, ..Surface::default() });
        let format = image_format::PRE_RELEASE | 1;
        let hello = Hello { range: ProtocolRange::single(PROTOCOL_VERSION), caps: Capabilities(0) };
        let session = |inbound: Option<usize>| {
            let ack = target_respond(
                &hello,
                ProtocolRange::single(PROTOCOL_VERSION),
                Capabilities(0),
                identity.clone(),
                inbound,
                Some(&[format]),
            )
            .expect("one version both speak");
            host_finish(&HelloAck::decode(&ack.encode()).expect("an acknowledgement decodes"), Capabilities(0))
        };
        let silent = session(None);
        assert_eq!(deploy_chunk_len(&silent, TargetKind::Usb), 8192);
        assert_eq!(deploy_chunk_len(&silent, TargetKind::Tcp), 8192);
        assert_eq!(deploy_chunk_len(&silent, TargetKind::Serial), 256);
        assert_eq!(silent.max_inbound_payload, None, "no limit was made up for the carrier");
        assert_eq!(silent.image_format(msg::tier::CIL), None, "so the formats, which follow one, were not sent");
        let usb = session(Some(lamella_wire::MAX_PAYLOAD));
        assert_eq!(deploy_chunk_len(&usb, TargetKind::Usb), 8192);
        assert_eq!(usb.image_format(msg::tier::CIL), Some(format), "a carrier that declares carries them");
        let ring = session(Some(lamella_wire::max_payload_for_ring(512)));
        assert_eq!(deploy_chunk_len(&ring, TargetKind::Serial), 256);
        assert_eq!(ring.image_format(msg::tier::CIL), Some(format));
    }

    /// **A DEPLOY's PROGRESS IS WHAT THE TARGET ACKNOWLEDGED**, once per chunk, ending at the whole
    /// image.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn a_deploy_reports_each_acknowledged_chunk() {
        let image = vec![7u8; 20_000];
        let mut transport = MemTransport::new();
        transport.feed(&holds_nothing_with_a_window_of(3, 1 << 20));
        for _ in 0..3 {
            transport.feed(&xfer_ack(3));
        }
        let mut heard = Vec::new();
        let none = lamella_wire::Capabilities(0);
        let ack = deploy_image_with_progress(&mut transport, 3, &image, 8192, Duration::from_secs(5), none, &mut |written| {
            heard.push(written);
        });
        assert_eq!(ack, Ok(TransferAck::Accepted));
        assert_eq!(heard, [8192, 16384, 20_000]);
    }

    /// The same defect through the REAL deploy loop, which is what the clamp is actually protecting.
    /// `wire-flash` takes `chunk-bytes` straight off the command line, so 65536 is a value a person
    /// types. Un-clamped, the first chunk loses 9 bytes, the loop advances `offset` by the full 65536
    /// regardless, and the image arrives WITH A HOLE while the call still returns `Accepted` -- so the
    /// assertion that matters is coverage, not length.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn every_byte_crosses_even_when_the_caller_asks_for_an_oversized_chunk() {
        let image: Vec<u8> = (0..(2 * 65536 + 777)).map(|i| (i % 251) as u8).collect();
        let mut transport = MemTransport::new();
        transport.feed(&holds_nothing_with_a_window_of(3, 1 << 20));
        for _ in 0..8 {
            transport.feed(&xfer_ack(3));
        }

        let none = lamella_wire::Capabilities(0);
        let ack = deploy_image_blocking(&mut transport, 3, &image, 65536, Duration::from_secs(5), none)
            .expect("the in-memory carrier never errors");
        assert_eq!(ack, TransferAck::Accepted, "every chunk acked");

        let mut got = vec![0u8; image.len()];
        let mut covered = vec![false; image.len()];
        let mut reader = FrameReader::new();
        reader.push(&transport.take_sent());
        while let Some(frame) = reader.next_frame() {
            if frame.msg_type != deploy::DEPLOY_IMAGE {
                continue;
            }
            let offset = u32::from_le_bytes(frame.payload[0..4].try_into().unwrap()) as usize;
            for (i, byte) in frame.payload[8..].iter().enumerate() {
                got[offset + i] = *byte;
                covered[offset + i] = true;
            }
        }
        assert!(covered.iter().all(|c| *c), "a byte of the image never crossed, and the deploy said OK");
        assert_eq!(got, image, "the image reassembled wrong");
    }

    /// The bundle deploy's own version of the coverage test, plus the constraint that is NOT the
    /// image path's: **every offset must be 4-byte aligned**, because `deploy_bundle_chunk` refuses
    /// `offset % 4 != 0` outright. The caller here asks for 1,023 -- not a multiple of 4 -- which is
    /// exactly the value a person types. Un-rounded, chunk zero lands at offset 0 and is ACCEPTED,
    /// and every chunk after it is refused; the deploy then returns `Ok(false)` naming a bundle that
    /// is fine, so the assertion that matters is alignment and coverage together.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn every_bundle_chunk_starts_on_a_word_and_the_whole_bundle_crosses() {
        let bundle: Vec<u8> = (0..10_003).map(|i| (i % 251) as u8).collect();
        let mut transport = MemTransport::new();
        transport.feed(&holds_nothing_with_a_window_of(7, 1 << 20));
        for _ in 0..32 {
            transport.feed(&xfer_ack(7));
        }

        let none = lamella_wire::Capabilities(0);
        let ack = deploy_bundle_blocking(&mut transport, 7, &bundle, 1023, Duration::from_secs(5), none)
            .expect("the in-memory carrier never errors");
        assert_eq!(ack, TransferAck::Accepted, "every chunk acked");

        let mut got = vec![0u8; bundle.len()];
        let mut covered = vec![false; bundle.len()];
        let mut frames = 0usize;
        let mut reader = FrameReader::new();
        reader.push(&transport.take_sent());
        let asked = reader.next_frame().expect("the deploy asks the window first");
        assert_eq!(asked.msg_type, deploy::DEPLOY_STATUS);
        while let Some(frame) = reader.next_frame() {
            assert_eq!(
                frame.msg_type,
                deploy::DEPLOY_BUNDLE,
                "a bundle must never travel under another op"
            );
            let offset = u32::from_le_bytes(frame.payload[0..4].try_into().unwrap()) as usize;
            let total = u32::from_le_bytes(frame.payload[4..8].try_into().unwrap()) as usize;
            assert_eq!(offset % 4, 0, "offset {offset} is not word aligned; the target refuses it");
            assert_eq!(total, bundle.len(), "the total must be the whole bundle on EVERY frame");
            for (i, byte) in frame.payload[8..].iter().enumerate() {
                got[offset + i] = *byte;
                covered[offset + i] = true;
            }
            frames += 1;
        }
        assert!(frames > 1, "a 10 KB bundle at 1,020 bytes a chunk must actually chunk");
        assert!(covered.iter().all(|c| *c), "a byte never crossed and the deploy said OK");
        assert_eq!(got, bundle, "the bundle reassembled wrong");
    }

    /// An empty bundle is the CLEAR, and a clear that sends nothing is a clear that did not happen.
    /// `while offset < len` -- the image path's loop shape -- sends zero frames here and returns an
    /// acceptance, reporting a region wiped that still holds the old program.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn an_empty_bundle_still_sends_one_frame_because_that_is_the_clear() {
        let mut transport = MemTransport::new();
        transport.feed(&xfer_ack(9));

        let none = lamella_wire::Capabilities(0);
        let ack = deploy_bundle_blocking(&mut transport, 9, &[], 4096, Duration::from_secs(5), none)
            .expect("the in-memory carrier never errors");
        assert_eq!(ack, TransferAck::Accepted, "the clear was acked");

        let mut reader = FrameReader::new();
        reader.push(&transport.take_sent());
        let frame = reader.next_frame().expect("a clear must put ONE frame on the wire");
        assert_eq!(frame.msg_type, deploy::DEPLOY_BUNDLE);
        assert_eq!(frame.payload, vec![0u8; 8], "offset 0, total 0, and no bytes");
        assert!(reader.next_frame().is_none(), "a clear is exactly one frame");
    }

    /// A target that does not implement the op answers `ERROR`. Without an arm for it the loop polls
    /// to its deadline and reports `Closed` -- "the link is closed" for a board that answered
    /// immediately, which is the one reading that sends someone to check the cable.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn a_target_that_refuses_the_bundle_op_is_reported_as_refused_not_as_a_closed_link() {
        let mut transport = MemTransport::new();
        transport.feed(&encode_frame(lamella_wire::msg::ERROR, 5, &[]).expect("an ERROR frames"));
        transport.feed(&encode_frame(lamella_wire::msg::ERROR, 5, &[]).expect("an ERROR frames"));

        let none = lamella_wire::Capabilities(0);
        let error = deploy_bundle_blocking(&mut transport, 5, &[1, 2, 3, 4], 4096, Duration::from_secs(5), none)
            .expect_err("a refusal is an error, not an Ok(false)");
        assert!(
            matches!(error, TransportError::Refused { .. }),
            "expected Refused, got {error:?} -- a refusal reported as a timeout is the defect"
        );
    }

    /// The same rule for an image deploy and for a clear: a target that answers `ERROR` is
    /// reported as refusing, at once, and not as a link that went quiet.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn a_target_that_refuses_an_image_deploy_or_a_clear_is_reported_as_refused_at_once() {
        let patience = Duration::from_secs(2);
        let refused = encode_frame(lamella_wire::msg::ERROR, 5, &[]).expect("an ERROR frames");

        let mut transport = MemTransport::new();
        transport.feed(&refused);
        transport.feed(&refused);
        let started = Instant::now();
        let error = deploy_image_blocking(&mut transport, 5, &[1, 2, 3, 4], 4096, patience, lamella_wire::Capabilities(0))
            .expect_err("a refusal is an error, not an acceptance");
        assert!(matches!(error, TransportError::Refused { .. }), "expected Refused, got {error:?}");
        assert!(started.elapsed() < patience, "the image deploy waited its refusal out");

        let mut transport = MemTransport::new();
        transport.feed(&refused);
        let started = Instant::now();
        let error = deploy_blocking(&mut transport, 5, &[], patience).expect_err("a refused clear is an error");
        assert!(matches!(error, TransportError::Refused { .. }), "expected Refused, got {error:?}");
        assert!(started.elapsed() < patience, "the clear waited its refusal out");
    }

    /// **A CLEAR SAYS HOW MUCH IT ERASED WHERE THE TARGET REPORTS IT**, in the `u32` a deploy chunk's
    /// answer gives its prefix CRC, and 0 there is a target that does not say -- never a clear that
    /// erased nothing. A clear that did not finish is a refusal, and reports no count.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn a_clear_reports_the_bytes_the_target_says_it_erased() {
        use lamella_wire::msg::xfer;
        let patience = Duration::from_secs(2);
        let answering = |status: u8, count: u32| {
            let mut payload = vec![status];
            payload.extend_from_slice(&count.to_le_bytes());
            let mut transport = MemTransport::new();
            transport.feed(&encode_frame(deploy::XFER_RESULT, 7, &payload).expect("a 5-byte answer frames"));
            transport
        };
        assert_eq!(
            clear_deployed_blocking(&mut answering(xfer::MATCHED, 331_776), 7, patience),
            Ok(Cleared { ack: TransferAck::Accepted, erased: Some(331_776) })
        );
        assert_eq!(
            clear_deployed_blocking(&mut answering(xfer::MATCHED, 0), 7, patience),
            Ok(Cleared { ack: TransferAck::Accepted, erased: None }),
            "a target that does not report the count"
        );
        assert_eq!(
            clear_deployed_blocking(&mut answering(xfer::WRITE_FAILED, 4096), 7, patience),
            Ok(Cleared { ack: TransferAck::Rejected { chunk: 0 }, erased: None }),
            "an erase that did not finish"
        );
        assert_eq!(
            deploy_blocking(&mut answering(xfer::MATCHED, 331_776), 7, &[], patience),
            Ok(TransferAck::Accepted),
            "and the older call answers the same clear as it always did"
        );
    }

    /// A bundle deploy compares each acknowledgement with the prefix CRC of what was planned, as an
    /// image deploy does, and names the first chunk that differs -- blocking, and through the
    /// event-loop poll alike.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn a_bundle_deploy_names_the_first_chunk_whose_prefix_crc_differs() {
        use lamella_wire::{Capabilities, crc32, msg::xfer};
        let bundle: Vec<u8> = (0..12u8).collect();
        let prefix = |end: usize| crc32::of(&bundle[..end]);
        let ack = |crc: u32| {
            let mut payload = vec![xfer::MATCHED];
            payload.extend_from_slice(&crc.to_le_bytes());
            encode_frame(deploy::XFER_RESULT, 3, &payload).expect("a 5-byte ack frames")
        };
        let caps = Capabilities(Capabilities::DEPLOY_PREFIX_CRC);
        let timeout = Duration::from_secs(5);

        let mut transport = MemTransport::new();
        transport.feed(&holds_nothing_with_a_window_of(3, 4096));
        for end in [4, 8, 12] {
            transport.feed(&ack(prefix(end)));
        }
        assert_eq!(deploy_bundle_blocking(&mut transport, 3, &bundle, 4, timeout, caps), Ok(TransferAck::Accepted));

        let mut transport = MemTransport::new();
        transport.feed(&holds_nothing_with_a_window_of(3, 4096));
        transport.feed(&ack(prefix(4)));
        transport.feed(&ack(0xDEAD_BEEF));
        assert_eq!(
            deploy_bundle_blocking(&mut transport, 3, &bundle, 4, timeout, caps),
            Ok(TransferAck::Mismatched { chunk: 1, sent: prefix(8), reported: 0xDEAD_BEEF })
        );

        let mut chunks = BundleChunks::new(&bundle, 4);
        let first = chunks.next().expect("a first chunk");
        let mut transport = MemTransport::new();
        send_bundle_chunk(&mut transport, 3, &first).expect("the in-memory carrier never errors");
        transport.feed(&ack(0x0BAD_F00D));
        assert_eq!(
            try_recv_deploy_ack(&mut transport, 3, 0, Some(chunks.prefix_crc())),
            Ok(Some(TransferAck::Mismatched { chunk: 0, sent: prefix(4), reported: 0x0BAD_F00D }))
        );
    }

    /// Both halves take the SAME chunk shape. Where they differ is where the bytes land, and that is
    /// deliberate, so a header helpfully added here would be decoded as the first eight bytes of the
    /// program.
    ///
    /// A LOAD places an artifact and STARTS NOTHING, so the two halves have to both appear on the
    /// wire and in that order. This asserts what CROSSED rather than what came back: the completion
    /// event and its decode belong to the target-side runner, and a test that fed one here would be
    /// asserting the runner's shape rather than this driver's.
    #[test]
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    fn a_bundle_run_loads_in_chunks_and_then_starts_what_it_loaded() {
        let bundle: Vec<u8> = (0..64).map(|i| (i % 251) as u8).collect();
        let mut transport = MemTransport::new();
        transport.feed(&xfer_ack(6));

        let _ = run_bundle_blocking(&mut transport, 6, &bundle, Duration::from_millis(20));

        let mut reader = FrameReader::new();
        reader.push(&transport.take_sent());
        let load = reader.next_frame().expect("the load chunk");
        assert_eq!(load.msg_type, load::LOAD_BUNDLE);
        assert_eq!(&load.payload[0..4], &0u32.to_le_bytes(), "offset 0");
        assert_eq!(&load.payload[4..8], &(bundle.len() as u32).to_le_bytes(), "the whole length");
        assert_eq!(&load.payload[8..], &bundle[..], "then the bundle");

        let start = reader.next_frame().expect("the start");
        assert_eq!(start.msg_type, exec::EXEC);
        assert_eq!(start.payload, vec![exec::exec_source::LOADED, 0], "from RAM, running");
    }

    /// A target that goes on talking to someone else: until `until`, every poll is a frame at
    /// another sequence number, as a running program's output is, and silence after it. It records
    /// the type of everything it is sent.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    struct Chatty {
        until: Instant,
        sent: Vec<u8>,
    }

    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    impl Chatty {
        /// Chatter for three seconds, longer than any wait below, so a wait that reads on until the
        /// carrier falls silent is seen to.
        fn for_a_while() -> Self {
            Chatty { until: Instant::now() + Duration::from_secs(3), sent: Vec::new() }
        }

        /// Runs `wait` against chatter and says how long it took, which is under a second for a wait
        /// of [`CHATTY_BOUND`] that keeps its deadline.
        fn time<T>(wait: impl FnOnce(&mut Chatty) -> T) -> (T, Chatty, Duration) {
            let mut target = Chatty::for_a_while();
            let started = Instant::now();
            let answer = wait(&mut target);
            (answer, target, started.elapsed())
        }
    }

    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    impl Transport for Chatty {
        fn send(&mut self, msg_type: u8, _seq: u16, _payload: &[u8]) -> Result<(), TransportError> {
            self.sent.push(msg_type);
            Ok(())
        }

        fn poll(&mut self) -> Result<Option<Frame>, TransportError> {
            Ok((Instant::now() < self.until).then(|| Frame {
                msg_type: debug::EVT_OUTPUT,
                seq: 0x7777,
                payload: vec![debug::output::STDOUT, 0, b'.'],
            }))
        }
    }

    /// The bound every wait below is given.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    const CHATTY_BOUND: Duration = Duration::from_millis(600);

    /// **A WAIT ENDS AT ITS DEADLINE WHILE THE TARGET GOES ON TALKING**: every wait for an answer
    /// passed over frames for other requests and looked at its deadline only when the carrier fell
    /// silent, so a target sending them without pause -- a printing program -- held it for as long as
    /// it went on. The handshake is the first such wait, and it also sends its HELLO again on its
    /// interval while the chatter goes on.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn the_handshake_ends_at_its_deadline_and_asks_again_while_the_target_goes_on_talking() {
        let caps = lamella_wire::Capabilities(0);
        let (answer, target, took) = Chatty::time(|target| hello_blocking(target, 1, caps, CHATTY_BOUND));
        assert!(matches!(answer, Err(TransportError::Closed)), "got {answer:?}");
        assert!(took < Duration::from_secs(1), "took {took:?}");
        let hellos = target.sent.iter().filter(|&&sent| sent == lamella_wire::msg::HELLO).count();
        assert!(hellos >= 2, "asked again every 250 ms: {hellos}");
    }

    /// As above, for the question about what is deployed.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn the_deploy_status_question_ends_at_its_deadline_while_the_target_goes_on_talking() {
        let (answer, _, took) = Chatty::time(|target| deploy_status_blocking(target, 1, CHATTY_BOUND));
        assert_eq!(answer, Err(TransportError::Closed));
        assert!(took < Duration::from_secs(1), "took {took:?}");
    }

    /// As above, for an abort.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn an_abort_ends_at_its_deadline_while_the_target_goes_on_talking() {
        let (answer, _, took) = Chatty::time(|target| abort_blocking(target, 1, CHATTY_BOUND));
        assert_eq!(answer, Err(TransportError::Closed));
        assert!(took < Duration::from_secs(1), "took {took:?}");
    }

    /// As above, for the profile manifest.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn the_profile_question_ends_at_its_deadline_while_the_target_goes_on_talking() {
        let (answer, _, took) = Chatty::time(|target| profile_manifest_blocking(target, 1, CHATTY_BOUND));
        assert!(matches!(answer, Err(TransportError::Closed)), "got {answer:?}");
        assert!(took < Duration::from_secs(1), "took {took:?}");
    }

    /// As above, for a start, whose timeout is its own failure.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn a_start_ends_at_its_deadline_while_the_target_goes_on_talking() {
        let (answer, _, took) = Chatty::time(|target| {
            start_execution(target, 1, exec::exec_source::DEPLOYED, 0, CHATTY_BOUND)
        });
        assert_eq!(answer, Err(StartFailure::NoAnswer));
        assert!(took < Duration::from_secs(1), "took {took:?}");
    }

    /// As above, for a transfer's acknowledgement; and the look that does not wait takes one frame
    /// and says the answer is not in yet, rather than reading on while the target talks.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn a_transfer_acknowledgement_ends_at_its_deadline_while_the_target_goes_on_talking() {
        let (answer, _, took) = Chatty::time(|target| await_transfer_reply(target, 1, CHATTY_BOUND));
        assert_eq!(answer, Err(TransportError::Closed));
        assert!(took < Duration::from_secs(1), "took {took:?}");
        let (answer, _, took) = Chatty::time(|target| try_recv_bundle_ack(target, 1, 0));
        assert_eq!(answer, Ok(None));
        assert!(took < Duration::from_millis(100), "took {took:?}");
    }

    /// As above, for a program's result. Its wait polls a [`RunCollector`], whose poll read until
    /// the carrier fell silent, so the chatter held the wait inside one poll for as long as it went
    /// on.
    #[cfg(any(feature = "serial", feature = "usb", feature = "tcp"))]
    #[test]
    fn a_programs_result_ends_at_its_deadline_while_the_target_goes_on_talking() {
        let (answer, _, took) = Chatty::time(|target| eval_blocking(target, 1, b"program", CHATTY_BOUND));
        assert!(matches!(answer, Err(TransportError::Closed)), "got {answer:?}");
        assert!(took < Duration::from_secs(1), "took {took:?}");
    }
}

