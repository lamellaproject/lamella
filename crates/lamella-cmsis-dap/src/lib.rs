//! A CMSIS-DAP debug-probe host: connect to a target over SWD and run debug-port
//! transactions, built on the [`proto`] command layer and a byte-packet [`Transport`].

pub mod proto;

use lamella_probe_core::cortex_m;
use proto::{Ack, Port};

/// A failure exchanging a packet with the probe.
#[derive(Debug)]
pub struct TransportError(pub String);

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "probe transport error: {}", self.0)
    }
}
impl std::error::Error for TransportError {}

/// A byte-packet link to a CMSIS-DAP probe: write a command packet, read its reply.
pub trait Transport {
    /// Sends one command packet to the probe.
    fn write_packet(&mut self, data: &[u8]) -> Result<(), TransportError>;
    /// Reads one reply packet into `buf`, returning its length.
    fn read_packet(&mut self, buf: &mut [u8]) -> Result<usize, TransportError>;
}

/// The standard CMSIS-DAP v1 HID report size, and the FLOOR this crate assumes until a probe says
/// otherwise. Every probe answers at least this.
const PACKET: usize = 64;

/// The reply buffer, and the ceiling a negotiated packet size is clamped to.
///
/// **A REPLY LONGER THAN THE BUFFER IS A TRUNCATED REPLY**, so the buffer has to lead the
/// negotiation rather than follow it. 1 KiB covers the HID probes this crate drives -- an NXP
/// MCU-Link reports 1024, an EDBG 512 -- and a v2 bulk probe may advertise far more and is simply
/// used at this size, which is still 16x the floor.
///
/// **PUBLIC BECAUSE A CONSUMER GUARDS THIS EXACT NUMBER AT ITS OWN SEAM.** `lamella-wasm`'s host
/// transport refuses a host that reports more bytes than the buffer it was handed -- the one
/// failure that would otherwise decode bytes nobody wrote -- and a test of that refusal has to
/// over-report relative to the REAL capacity. Hardcoding it there made the buffer size a fact in
/// two places, and when this moved from 64 to 1024 the copy did not: the reply the test called
/// over-long began to fit, and the refusal correctly did not fire.
pub const MAX_PACKET: usize = 1024;

/// The SWD clock [`Dap::connect_swd`] and [`Dap::connect_swd_from_dormant`] ask the probe for before
/// their first sequence. A session stays at it until [`set_clock`](Dap::set_clock) asks for another.
pub const CONNECT_CLOCK_HZ: u32 = 1_000_000;

/// How many stale replies [`Dap::command`] will discard while looking for its own echo. Small on
/// purpose: it only has to cover the replies an abandoned session can leave queued, and each read
/// past the backlog costs a full transport timeout.
const STALE_REPLY_LIMIT: usize = 4;

/// The 128-bit dormant-to-SWD SELECTION ALERT (Arm ADIv5.1 / ADIv6): the fixed value every SWD-DP
/// recognizes to leave the dormant state, least-significant bit first. Followed by the 8-bit SWD
/// activation code `0x1A`. Used by [`Dap::connect_swd_from_dormant`].
const DORMANT_TO_SWD_ALERT: [u8; 16] = [
    0x92, 0xf3, 0x09, 0x62, 0x95, 0x2d, 0x85, 0x86, 0xe9, 0xaf, 0xdd, 0xe3, 0xa2, 0x0e, 0xbc, 0x19,
];

/// The DP registers a session's power requests live in (ADIv5.2, IHI 0031G, B2.2).
const DP_CTRL_STAT: u8 = 0x4;
const DP_SELECT: u8 = 0x8;
/// `SELECT.DPBANKSEL`. DP register `0x4` is `CTRL/STAT` only while it is 0 (IHI 0031G, B2.2.9; IHI 0074E,
/// B2.2.11); in another bank it is `DLCR`, `TARGETID` or another register.
const DPBANKSEL: u32 = 0xf;
/// `CTRL/STAT.CDBGPWRUPREQ` and `CTRL/STAT.CSYSPWRUPREQ`, the debug and system power requests.
const POWER_REQUESTS: u32 = (1 << 28) | (1 << 30);

/// MEM-AP CSW for 32-bit memory accesses with single auto-increment: reserved bit +
/// master-type debug + HPROT data + DbgStatus + size-word + single-increment.
const CSW_WORD: u32 = 0x2300_0052;

/// MEM-AP CSW for sub-word accesses: [`CSW_WORD`]'s master/HPROT shape with Size = 8- or 16-bit
/// and auto-increment off. Sub-word DRW data rides the byte lane of its address (ADIv5 B2.2.2):
/// a byte at address A occupies DRW bits `[8*(A&3) +: 8]`, a halfword `[8*(A&2) +: 16]`.
const CSW_BYTE: u32 = 0x2300_0040;
const CSW_HALF: u32 = 0x2300_0041;

const DHCSR: u32 = 0xe000_edf0;
const DCRSR: u32 = 0xe000_edf4;
const DCRDR: u32 = 0xe000_edf8;
const DBGKEY: u32 = 0xa05f_0000;
const C_DEBUGEN: u32 = 1 << 0;
const C_HALT: u32 = 1 << 1;
const C_STEP: u32 = 1 << 2;
const C_MASKINTS: u32 = 1 << 3;
const S_REGRDY: u32 = 1 << 16;
const S_HALT: u32 = 1 << 17;
const S_RESET_ST: u32 = 1 << 25;
const DCRSR_WRITE: u32 = 1 << 16;


const AIRCR: u32 = 0xe000_ed0c;
const AIRCR_SYSRESETREQ: u32 = 0x05fa_0004;
const DEMCR: u32 = 0xe000_edfc;
const VC_CORERESET: u32 = 1 << 0;

const FP_CTRL: u32 = 0xe000_2000;
const FP_COMP0: u32 = 0xe000_2008;
const FP_CTRL_KEY: u32 = 1 << 1;
const FP_CTRL_ENABLE: u32 = 1 << 0;

#[cfg(feature = "usbhid")]
impl Transport for lamella_usbhid::Device {
    fn write_packet(&mut self, data: &[u8]) -> Result<(), TransportError> {
        self.write_report(data)
            .map_err(|e| TransportError(e.to_string()))
    }
    fn read_packet(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        self.read_report(buf, std::time::Duration::from_millis(1000))
            .map_err(|e| TransportError(e.to_string()))
    }
}

#[cfg(feature = "usbbulk")]
impl Transport for lamella_usbbulk::Device {
    fn write_packet(&mut self, data: &[u8]) -> Result<(), TransportError> {
        lamella_usbbulk::Device::write_packet(self, data).map_err(|e| TransportError(e.to_string()))
    }
    fn read_packet(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        lamella_usbbulk::Device::read_packet(self, buf, std::time::Duration::from_millis(1000))
            .map_err(|e| TransportError(e.to_string()))
    }
}

/// An error from a debug operation.
#[derive(Debug)]
pub enum DapError {
    /// The packet transport failed.
    Transport(TransportError),
    /// A reply could not be decoded.
    Proto(proto::ProtoError),
    /// The probe's reply echoed the wrong command id.
    Unexpected {
        /// The command id sent.
        expected: u8,
        /// The command id received.
        got: u8,
    },
    /// A transfer returned a non-OK acknowledge.
    Ack(Ack),
    /// The probe does not implement the command sent (it replied `0xFF` rather than echoing).
    Unsupported {
        /// The command id the probe refused.
        command: u8,
    },
    /// The probe accepted the command and reported that it FAILED: a non-`DAP_OK` status byte.
    Status {
        /// The command id sent.
        command: u8,
        /// The status byte returned (`0xFF` is `DAP_ERROR`; other values are undefined).
        status: u8,
    },
    /// An operation polled past its limit without completing (names what was awaited).
    Timeout(&'static str),
    /// The target device reported an operation failure (names the device-side condition) --
    /// e.g. a flash controller refusing a command or failing its post-write verify.
    Device(&'static str),
}

impl std::fmt::Display for DapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DapError::Transport(e) => write!(f, "{e}"),
            DapError::Proto(e) => write!(f, "malformed probe reply: {e:?}"),
            DapError::Unexpected { expected, got } => {
                write!(
                    f,
                    "probe echoed command {got:#04x}, expected {expected:#04x}"
                )
            }
            DapError::Ack(ack) => write!(f, "{}", lamella_probe_core::ProbeError::Ack((*ack).into())),
            DapError::Unsupported { command } => write!(
                f,
                "the probe does not implement command {command:#04x}"
            ),
            DapError::Status { command, status } => {
                let meaning = if *status == proto::DAP_ERROR { " (DAP_ERROR)" } else { "" };
                write!(f, "command {command:#04x} failed: status {status:#04x}{meaning}")
            }
            DapError::Timeout(what) => write!(f, "timed out waiting for {what}"),
            DapError::Device(what) => write!(f, "target device error: {what}"),
        }
    }
}
impl std::error::Error for DapError {}

impl From<TransportError> for DapError {
    fn from(e: TransportError) -> Self {
        DapError::Transport(e)
    }
}
impl From<proto::ProtoError> for DapError {
    fn from(e: proto::ProtoError) -> Self {
        DapError::Proto(e)
    }
}

/// The scratch frame a [`Dap::call_target`] invocation runs in: a stack top and a return-trap address,
/// both in the TARGET's RAM (chip-specific, so the caller supplies them -- e.g. `0x2004_0000` /
/// `0x2000_0000` on an RP2350), plus the halt-poll budget (raise it for a long-running callee such as a
/// flash erase, which can take many polls to return).
#[derive(Debug, Clone, Copy)]
pub struct CallFrame {
    /// Scratch stack top (full-descending SP), in target RAM.
    pub sp: u32,
    /// Return-trap address, in target RAM: [`Dap::call_target`] plants a `BKPT` here and points LR at it.
    /// The word at this address is clobbered.
    pub trap: u32,
    /// How many times to poll for the return halt before giving up.
    pub poll_tries: u32,
}

impl CallFrame {
    /// A frame with a default halt-poll budget; set `poll_tries` higher for a long-running callee.
    pub fn new(sp: u32, trap: u32) -> CallFrame {
        CallFrame {
            sp,
            trap,
            poll_tries: 8000,
        }
    }
}

/// A connected CMSIS-DAP probe driving a target over SWD.
///
/// **A session leaves each debug port's power requests as it found them,** however it ends: through
/// [`release`](Self::release), or with the `Dap` dropped.
pub struct Dap<T: Transport> {
    transport: T,
    /// Why the link to the probe was given up on, once it failed; see [`command`](Self::command).
    stopped: Option<String>,
    reply: [u8; MAX_PACKET],
    /// The probe's own maximum command/reply size, from `DAP_Info` 0xFF, learned during a connect.
    /// [`PACKET`] until then -- the floor, which is correct for any probe and optimal for some.
    packet_size: usize,
    /// The debug ports this session has reached, and what it found and wrote in each one's `CTRL/STAT`.
    ports: Ports,
}

/// The debug ports a session has reached, as far as it knows them, kept so that every power request it
/// raises is given back when it ends.
#[derive(Default)]
struct Ports {
    /// The port the wire addresses: the id of the `TARGETSEL` that followed the last line reset, or
    /// `None` when none did, and a line reset alone reaches the port.
    addressed: Option<u32>,
    /// `SELECT` as this session last wrote it to that port, while that is known.
    select: Option<u32>,
    /// The power requests of each port whose `CTRL/STAT` this session has reached.
    requests: Vec<Requests>,
}

/// One port's power requests, as a session found them and as it last wrote them.
struct Requests {
    /// The port, as [`Ports::addressed`] names it.
    addressed: Option<u32>,
    /// The requests the port held when the session first reached its `CTRL/STAT`.
    found: u32,
    /// The word the session last wrote to its `CTRL/STAT`.
    written: Option<u32>,
}

impl Ports {
    /// Whether DP register `0x4` is `CTRL/STAT` on the port the wire addresses: only while
    /// `SELECT.DPBANKSEL` is known to be 0.
    fn at_ctrl_stat(&self) -> bool {
        self.select.is_some_and(|select| select & DPBANKSEL == 0)
    }

    /// The requests of the port the wire addresses, once the session has reached its `CTRL/STAT`.
    fn here(&mut self) -> Option<&mut Requests> {
        let addressed = self.addressed;
        self.requests.iter_mut().find(|requests| requests.addressed == addressed)
    }

    /// The word the addressed port's `CTRL/STAT` was read holding, kept when it is the session's first.
    fn read_ctrl_stat(&mut self, word: u32) {
        if self.here().is_none() {
            self.requests.push(Requests { addressed: self.addressed, found: word & POWER_REQUESTS, written: None });
        }
    }

    /// A line reset, then `addressed`: the id of the `TARGETSEL` that followed it, or none.
    fn line_reset(&mut self, addressed: Option<u32>) {
        let same = addressed == self.addressed;
        self.select = self.select.filter(|select| same && select & DPBANKSEL == 0);
        self.addressed = addressed;
    }
}

impl<T: Transport> Dap<T> {
    /// Wraps a packet transport.
    pub fn new(transport: T) -> Self {
        Dap {
            transport,
            stopped: None,
            reply: [0; MAX_PACKET],
            packet_size: PACKET,
            ports: Ports::default(),
        }
    }

    /// The probe's negotiated maximum packet size in bytes -- [`PACKET`] until a connect learns it.
    #[must_use]
    pub fn packet_size(&self) -> usize {
        self.packet_size
    }

    /// How many 32-bit words one block transfer carries, read or write.
    ///
    /// The two framings differ by a byte -- a write command is `[cmd, 0, count_lo, count_hi,
    /// request]` and a read REPLY is `[cmd, count_lo, count_hi, ack]` -- so a 64-byte packet truly
    /// carries 14 words written and 15 read. **This takes the larger header for both**, so one
    /// number describes the split.
    ///
    /// Deliberately, and not for tidiness: 14 is what every 64-byte probe has used since this crate
    /// existed, and widening the FLOOR to 15 would be an unmeasured behaviour change riding along
    /// with a change about something else. The cost at the other end is one word in 127.
    fn words_per_packet(&self) -> usize {
        (self.packet_size - 5) / 4
    }

    /// Asks the probe its packet size and adopts it, clamped to [`PACKET`]..=[`MAX_PACKET`].
    ///
    /// **A PROBE THAT DOES NOT ANSWER KEEPS THE FLOOR**, which is why this returns nothing and
    /// cannot fail a connect: [`PACKET`] is the size every probe carries, so it is safe to assume
    /// about one that will not say -- and a probe that will not say is a probe to believe the least
    /// about. The clamp is not defensive dressing -- the reply buffer is fixed, and a size above it
    /// would turn every large read into a silently truncated one.
    ///
    /// # What it is worth, and what it is not
    ///
    /// A probe answering 512 carries 126 words a packet against the floor's 14 -- about a NINTH of
    /// the round trips. That is not a ninth of the TIME, and the difference is the useful part:
    /// measured A/B on one board, a 1 MiB read went 27.3-29.3 s to 17.9 s and an 8 KiB write
    /// 374.8 ms to 303.3 ms. **Roughly 1.5x on bulk reads and 1.25x on writes, because the SWD wire
    /// time dominates and only the per-packet overhead is removed.** A probe that reports the floor
    /// is unaffected, exactly: 41.2 s against 41.3 s on the same measurement.
    fn adopt_packet_size(&mut self) {
        if let Ok(bytes) = self.info_bytes(0xff)
            && bytes.len() >= 2
        {
            let reported = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
            self.packet_size = reported.clamp(PACKET, MAX_PACKET);
        }
    }

    /// The underlying transport, for inspection (e.g. a test mock's record of sent packets).
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Sends a command and returns the reply slice, checking the command-id echo AND the reply's
    /// status.
    ///
    /// A MISMATCHED ECHO IS RESYNCHRONIZED, NOT REPORTED, and that is what makes a probe
    /// recoverable. Replies are strictly ordered one per command, so an echo that names a
    /// different command means the pipe still holds a reply nobody read -- which is what an
    /// earlier session leaves behind when it is killed between writing and reading. Failing on
    /// that error leaves the stale reply queued, so the NEXT session reads it, fails the same way,
    /// and leaves its own: the probe stays poisoned until it is physically unplugged, and the
    /// symptom is a pair of errors that alternate as each run shifts the queue by one. Discarding
    /// replies until the echo matches consumes the backlog and ends it.
    ///
    /// **BUT A REFUSAL IS NOT A STALE REPLY, AND READING PAST ONE IS HOW A COMMAND FAILS
    /// SILENTLY.** A probe answers a command it does not implement with [`proto::INVALID_COMMAND`]
    /// in place of the echo, and a probe that ran the command but could not carry it out answers
    /// [`proto::DAP_ERROR`] in the status byte. Read neither, and an unimplemented command is
    /// indistinguishable from a completed one: the resync loop discards the refusal as though it
    /// were backlog, the probe -- having already answered -- sends nothing more, and the operation
    /// surfaces several steps later as a transport timeout naming a command that had nothing to do
    /// with the cause. Both are reported against the command that earned them.
    ///
    /// The two checks stay distinct because they can disagree: a refusal that IS stale backlog is
    /// still recoverable, so a [`proto::INVALID_COMMAND`] reply is only fatal once the loop fails
    /// to find this command's own echo behind it.
    ///
    /// # A LINK THAT FAILED IS ASKED NOTHING MORE
    ///
    /// A failure of the link itself -- a write or a read the transport could not complete, a reply
    /// that never came within the read's timeout, replies that never echo the command, a reply too
    /// short for its command -- ends the session's use of the probe: every later command fails at
    /// once with the same reason, and nothing more is written to or read from the probe.
    ///
    /// Resynchronizing cannot cover this, because the stale reply is not always another command's.
    /// A reply that arrives after its read gave up waits in the pipe, and when the next command is
    /// the same one -- a read polled in a loop -- its echo matches: that read returns the previous
    /// one's data, or a write is acknowledged by a reply that was not its own, and nothing says so.
    /// And a probe that stopped answering is not helped by more commands; each costs a full timeout.
    ///
    /// An acknowledge the target gave -- `WAIT`, `FAULT` -- and a refusal or a failed status the
    /// probe gave are answers that came, so they never end the session.
    fn command(&mut self, request: &[u8]) -> Result<&[u8], DapError> {
        if let Some(why) = &self.stopped {
            return Err(DapError::Transport(TransportError(why.clone())));
        }
        match self.exchange(request) {
            Ok(n) => Ok(&self.reply[..n]),
            Err(error) => Err(self.give_up_on_a_failed_link(error)),
        }
    }

    /// Records `error` as the reason the link was given up on, when it is a failure of the link
    /// itself rather than an answer that came ([`command`](Self::command)), and hands it back.
    fn give_up_on_a_failed_link(&mut self, error: DapError) -> DapError {
        let why = match &error {
            DapError::Transport(failed) => Some(failed.0.clone()),
            DapError::Unexpected { .. } | DapError::Proto(_) => Some(error.to_string()),
            DapError::Ack(_)
            | DapError::Unsupported { .. }
            | DapError::Status { .. }
            | DapError::Timeout(_)
            | DapError::Device(_) => None,
        };
        if self.stopped.is_none() {
            self.stopped = why;
        }
        error
    }

    /// A reply the transfer that asked for it could not decode is a failure of the link, as a
    /// reply that never came is ([`command`](Self::command)).
    fn decoded<V>(&mut self, reply: Result<V, proto::ProtoError>) -> Result<V, DapError> {
        reply.map_err(|short| self.give_up_on_a_failed_link(short.into()))
    }

    /// One command's exchange for [`command`](Self::command): the write, then reads until its own
    /// reply, which is left in the reply buffer; answers that reply's length.
    fn exchange(&mut self, request: &[u8]) -> Result<usize, DapError> {
        self.transport.write_packet(request)?;
        let want = request.first().copied().unwrap_or(0);
        let mut got = None;
        let mut matched = None;
        let mut refused = false;
        for _ in 0..=STALE_REPLY_LIMIT {
            let n = match self.transport.read_packet(&mut self.reply) {
                Ok(n) => n,
                Err(_) if refused => return Err(DapError::Unsupported { command: want }),
                Err(e) => return Err(e.into()),
            };
            let Some(&echo) = self.reply[..n].first() else {
                continue;
            };
            if echo == want {
                matched = Some(n);
                break;
            }
            got = Some(echo);
            refused |= echo == proto::INVALID_COMMAND;
        }
        let n = match matched {
            Some(n) => n,
            None if refused => return Err(DapError::Unsupported { command: want }),
            None => {
                return Err(match got {
                    Some(got) => DapError::Unexpected { expected: want, got },
                    None => DapError::Proto(proto::ProtoError::Truncated),
                });
            }
        };
        if proto::has_status_byte(want) {
            let status = self.reply[..n].get(1).copied().unwrap_or(proto::DAP_ERROR);
            if status != proto::DAP_OK {
                return Err(DapError::Status { command: want, status });
            }
        }
        Ok(n)
    }

    /// Reads a `DAP_Info` string from the probe itself (no target involved): `id` 0x01 vendor,
    /// 0x02 product, 0x03 serial, 0x04 CMSIS-DAP protocol version, 0x09 firmware version on
    /// probes that report one. Empty when the probe does not populate the id.
    pub fn info_string(&mut self, id: u8) -> Result<String, DapError> {
        let bytes = self.info_bytes(id)?;
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }

    /// Reads a raw `DAP_Info` value -- the info block after the length byte -- for the numeric ids:
    /// 0xF0 Capabilities (a bitfield: bit 0 SWD, bit 1 JTAG, ...), 0xFE packet count, 0xFF packet
    /// size (u16, little-endian). The string ids are better read through
    /// [`info_string`](Self::info_string). Empty when the probe does not populate the id.
    pub fn info_bytes(&mut self, id: u8) -> Result<Vec<u8>, DapError> {
        let reply = self.command(&proto::info(id))?;
        let len = reply.get(1).copied().unwrap_or(0) as usize;
        Ok(reply.get(2..2 + len).unwrap_or(&[]).to_vec())
    }

    /// Asks the probe for `port` and confirms it actually selected it.
    ///
    /// `DAP_Connect` answers with the port it initialized rather than a status byte, and
    /// [`proto::CONNECT_FAILED`] is how it reports that it could not. That is a refusal in a field
    /// nothing was reading: a probe with no SWD support, or one whose mode is pinned to JTAG,
    /// answered "failed" and every subsequent transaction then failed for its own reasons, none of
    /// which named the connect.
    fn connect_port(&mut self, port: Port) -> Result<(), DapError> {
        let reply = self.command(&proto::connect(port))?;
        match reply.get(1).copied().unwrap_or(proto::CONNECT_FAILED) {
            proto::CONNECT_FAILED => Err(DapError::Device("probe could not initialize SWD mode")),
            got if got != port as u8 => Err(DapError::Device("probe selected a different port")),
            _ => Ok(()),
        }
    }

    /// Connects to the target over SWD: select the port, set the clock, then send the
    /// line-reset and JTAG-to-SWD switch sequence (ADIv5). Clocks at [`CONNECT_CLOCK_HZ`]; see
    /// [`connect_swd_at`](Self::connect_swd_at) to choose the rate.
    pub fn connect_swd(&mut self) -> Result<(), DapError> {
        self.connect_swd_at(CONNECT_CLOCK_HZ)
    }

    /// Asks the probe to clock every transfer after this one at `clock_hz` or below --
    /// `DAP_SWJ_Clock`.
    ///
    /// **THE RATE IS A CEILING**: the command selects the MAXIMUM SWCLK frequency, so a probe that
    /// cannot make `clock_hz` exactly runs below it, never above. A probe that refuses the rate
    /// answers `DAP_ERROR`, reported as [`DapError::Status`].
    pub fn set_clock(&mut self, clock_hz: u32) -> Result<(), DapError> {
        self.command(&proto::swj_clock(clock_hz))?;
        Ok(())
    }

    /// Asks the PROBE to reset the target, however this probe must -- `DAP_ResetTarget`.
    ///
    /// Returns whether the probe reports having executed a device-specific reset sequence: `true`
    /// means it did something, `false` means it accepted the command and performed no vendor
    /// sequence. **Both are successful replies**, and the difference is the whole value of the
    /// return -- see [`proto::reset_target`].
    ///
    /// # When to reach for this rather than the pins
    ///
    /// Use it when the board's reset path is not a line the host can name: the probe performs
    /// whatever sequence that board needs. Where nRESET IS host-addressable, prefer
    /// [`reset_extension`](Self::reset_extension), which additionally stops the application from
    /// running -- something no reset alone does.
    ///
    /// NOTE what a `false` return does and does not say, because it is narrower than it looks. It
    /// says the probe reports running no DEVICE-SPECIFIC sequence. It does not say the target was
    /// not reset: a probe is free to answer `false` and reset the part anyway through its ordinary
    /// reset line, and at least one does -- an nEDBG reports `Execute` clear on every call while
    /// the target's own `S_RESET_ST` shows it was reset. Nor does it establish that the board's
    /// reset path is unreachable by other means.
    ///
    /// So `false` is not a reason to report a failed reset. Confirm with
    /// [`took_reset`](Self::took_reset), which asks the core.
    ///
    /// **SO `Ok(false)` IS AN ANSWER, NOT A FAILURE**: it means "this probe has no reset of its
    /// own, use [`swj_pins`](Self::swj_pins)". The two are alternatives rather than a fallback
    /// chain -- on some probes only one of them moves the line.
    ///
    /// # Errors
    /// When the probe rejects the command or the transport fails. **A probe whose firmware
    /// predates the command answers [`proto::INVALID_COMMAND`], which is a different thing from
    /// `Execute` 0 and arrives here as an error rather than as `Ok(false)`**: one says the probe
    /// has no reset of its own, the other that it does not know the question. It arrives as
    /// [`DapError::Unsupported`], and there is no capability bit to check first.
    pub fn reset_target(&mut self) -> Result<bool, DapError> {
        let reply = self.command(&proto::reset_target())?;
        Ok(reply.get(2).is_some_and(|execute| execute & 1 != 0))
    }

    /// [`connect_swd`](Self::connect_swd) at a chosen SWCLK frequency.
    ///
    /// Worth reaching for on a hand-wired link. Jumper leads with no ground return per signal are
    /// poor transmission lines, and a target that will not acknowledge at MHz rates often answers
    /// perfectly at a few hundred kHz -- a failure that looks exactly like bad wiring while the
    /// wiring is fine.
    pub fn connect_swd_at(&mut self, clock_hz: u32) -> Result<(), DapError> {
        self.connect_port(Port::Swd)?;
        self.set_clock(clock_hz)?;
        self.command(&proto::swd_configure(0, false))?;
        self.command(&proto::transfer_configure(0, 250, 100))?;
        self.adopt_packet_size();
        self.ports.line_reset(None);
        self.command(&proto::swj_sequence(51, &[0xff; 7]))?;
        self.command(&proto::swj_sequence(16, &[0x9e, 0xe7]))?;
        self.command(&proto::swj_sequence(51, &[0xff; 7]))?;
        self.command(&proto::swj_sequence(8, &[0x00]))?;
        Ok(())
    }

    /// Connects to the target over SWD when it powers up in the DORMANT state (the Arm ADIv5.1 / ADIv6
    /// low-power debug state modern parts -- e.g. the RP2350 -- boot into, where the DP ignores the plain
    /// JTAG-to-SWD switch [`connect_swd`] sends). Leaving dormant takes the fixed 128-bit SELECTION ALERT
    /// followed by the SWD activation code, after which the DP is a normal reset-state SWD-DP and a
    /// [`read_idcode`](Self::read_idcode) confirms the link.
    ///
    /// The alert value and the `0x1A` activation code are Arm-architectural constants (every SWD-DP
    /// recognizes them); the bit stream is least-significant-bit-first, matching every other SWD sequence.
    ///
    /// This wakes the bus, not a particular port. On a part that puts several debug ports on ONE SWD bus
    /// every port stays tristated until one is addressed, so follow this with
    /// [`select_multidrop_target`](Self::select_multidrop_target). An ADIv6 DP addresses its APs by
    /// address rather than by the ADIv5 `APSEL` field; [`lamella_probe_core::ArmDap`]'s memory
    /// initialization finds the one that reaches the processor from the port's own ROM table.
    pub fn connect_swd_from_dormant(&mut self) -> Result<(), DapError> {
        self.connect_port(Port::Swd)?;
        self.set_clock(CONNECT_CLOCK_HZ)?;
        self.wake_swd_from_dormant()
    }

    /// The wire sequences that bring a DORMANT SWD port to a reset-state SW-DP, and nothing else: no
    /// `DAP_Connect`, which can drive nRESET and so release a target held in reset, and no
    /// `DAP_SWJ_Clock`, so the probe stays as its last connect configured it.
    fn wake_swd_from_dormant(&mut self) -> Result<(), DapError> {
        self.ports.line_reset(None);
        self.command(&proto::swj_sequence(8, &[0xff]))?;
        self.command(&proto::swj_sequence(128, &DORMANT_TO_SWD_ALERT))?;
        self.command(&proto::swj_sequence(12, &[0xa0, 0x01]))?;
        self.command(&proto::swj_sequence(51, &[0xff; 7]))?;
        self.command(&proto::swj_sequence(8, &[0x00]))?;
        Ok(())
    }

    /// Puts an SWD debug port back into the dormant state: a line reset, then the 16-bit SWD-to-dormant
    /// select sequence, with no idle cycles between them (ADIv6.0, IHI 0074E, B5.3).
    ///
    /// A port in the dormant state ignores everything but a selection alert, so
    /// [`connect_swd_from_dormant`](Self::connect_swd_from_dormant) is what reaches it next. A caller
    /// that woke a port only to read it uses this to leave the port as it found it.
    pub fn swd_to_dormant(&mut self) -> Result<(), DapError> {
        self.ports.line_reset(None);
        self.command(&proto::swj_sequence(51, &[0xff; 7]))?;
        self.command(&proto::swj_sequence(16, &[0xbc, 0xe3]))?;
        Ok(())
    }

    /// Releases the debug port: the probe stops driving SWCLK/SWDIO and the target is left to run.
    ///
    /// **A diagnostic that connects and never releases can leave a board unusable**, and it looks
    /// like the board's fault rather than the tool's: a debug port abandoned mid-transaction can
    /// stop the application running and the device enumerating, so the next person sees dead
    /// hardware rather than a tool that did not tidy up. Any tool that only inspects should end
    /// here, and one whose sequence may fail partway should end here on the failing path too.
    ///
    /// **It first gives back every power request the session raised,** on the port that got it, so
    /// each port is left with the requests it was found with. A request left set outlives the session:
    /// on an RP2350, `CSYSPWRUPREQ` stops the program making any power state transition of its own for
    /// as long as it stays set (RP2350 datasheet, 6.2.3.3), and on an RP2040's rescue port
    /// `CDBGPWRUPREQ` holds the whole chip in reset (RP2040 datasheet, 2.3.4.2 and 2.12.1). The
    /// give-back only ever lowers a request. Its errors are not reported, and the disconnect is still
    /// sent. A `Dap` dropped without a release gives the requests back too, and sends no disconnect.
    ///
    /// **The disconnect is sent even where the link to the probe has failed,** in the give-back or
    /// before it: it is the one command asked past that failure, sent once, and the release ends with
    /// its answer or its failure. It is what hands the wires back, so a probe that answers again gets
    /// it, and one that has gone costs no more than its one try.
    pub fn release(&mut self) -> Result<(), DapError> {
        self.give_back();
        match self.exchange(&proto::disconnect()) {
            Ok(_) => Ok(()),
            Err(error) => Err(self.give_up_on_a_failed_link(error)),
        }
    }

    /// Lowers every power request the session raised and did not lower itself, on the port it raised
    /// it on, then forgets the ports. **It never raises one,** so a request the session found set stays
    /// set, and one it lowered stays lowered.
    ///
    /// A port is reached as it was when the request was made: by its `TARGETSEL`, or by a line reset
    /// alone. `CTRL/STAT` is written in bank 0, with `SELECT` moved to bank 0 first where the session
    /// left another. An error leaves that port as it is and goes on to the next, unless the probe itself
    /// failed, when nothing more is sent: a probe that has gone costs one timeout here, not one a port.
    fn give_back(&mut self) {
        let now = self.ports.addressed;
        let mut owed = std::mem::take(&mut self.ports.requests);
        owed.sort_by_key(|requests| requests.addressed != now);
        for requests in owed {
            let Some(written) = requests.written else { continue };
            let raised = written & POWER_REQUESTS & !requests.found;
            if raised == 0 {
                continue;
            }
            let given = self
                .address(requests.addressed)
                .and_then(|()| self.select_ctrl_stat())
                .and_then(|()| self.transfer_write(proto::dp_write(DP_CTRL_STAT), written & !raised));
            if let Err(DapError::Transport(_)) = given {
                break;
            }
        }
        self.ports.requests.clear();
    }

    /// Addresses the port `addressed` names, unless the wire addresses it already: by its `TARGETSEL`,
    /// or, for a port reached with none, by a line reset and the `DPIDR` read that must follow one.
    fn address(&mut self, addressed: Option<u32>) -> Result<(), DapError> {
        if addressed == self.ports.addressed {
            return Ok(());
        }
        match addressed {
            Some(target_id) => self.select_multidrop_target(target_id).map(drop),
            None => {
                self.ports.line_reset(None);
                self.command(&proto::swj_sequence(51, &[0xff; 7]))?;
                self.command(&proto::swj_sequence(8, &[0x00]))?;
                self.read_idcode().map(drop)
            }
        }
    }

    /// Moves `SELECT.DPBANKSEL` to 0, unless it is known to be 0 already.
    fn select_ctrl_stat(&mut self) -> Result<(), DapError> {
        if self.ports.at_ctrl_stat() {
            return Ok(());
        }
        let select = self.ports.select.map_or(0, |select| select & !DPBANKSEL);
        self.write_dp(DP_SELECT, select)
    }

    /// Reads the current levels of the probe's SWD pins, without driving anything.
    ///
    /// The one diagnostic that separates "the target is not answering" from "there is no target":
    /// every transaction failure looks identical on a bus with nothing attached, so a run that
    /// concludes anything about a wire protocol should be able to say the wire exists first.
    ///
    /// Bit 0 is SWCLK, bit 1 SWDIO, bit 7 nRESET (CMSIS-DAP `DAP_SWJ_Pins`).
    ///
    /// **THE LEVELS ARE AT INDEX 1, AND TAKING INDEX 0 PRODUCES A CONFIDENT WRONG DIAGNOSIS
    /// RATHER THAN AN ERROR.** The reply is `0x10 | Pin Input`, so index 0 is the echoed command id
    /// -- a constant `0x10`, whose only set bit is bit 4, which is not an assigned pin. Read from
    /// there, SWCLK, SWDIO and nRESET all appear LOW on a perfectly good link, which is precisely
    /// the signature of an absent target. A tool whose whole purpose is to answer "is anything on
    /// the wire" then answers "no" about a board that is connected, powered and working.
    pub fn read_swd_pins(&mut self) -> Result<u8, DapError> {
        let reply = self.command(&proto::swj_pins(0, 0, 0))?;
        Ok(reply.get(1).copied().unwrap_or(0))
    }

    /// Selects ONE debug port on a shared multi-drop SWD bus, then confirms it answers.
    ///
    /// # Why this exists, and why it is a bit sequence rather than a transfer
    ///
    /// A part that puts several debug ports on one SWD bus gives each an address, and **every port
    /// tristates its outputs until one is addressed** -- so on such a part nothing responds at all
    /// until this runs, including the `DPIDR` read that would normally prove the link.
    ///
    /// The select write is the one DP write **nobody acknowledges**: the ports that were not
    /// addressed have gone quiet, and the one that was has not yet taken over the bus, so the three
    /// acknowledge bits are driven by no one. A normal `DAP_Transfer` reports that as a protocol
    /// fault, which is why this is driven as a raw bit sequence instead.
    ///
    /// # The sequence, and the one thing that has to be RELEASED rather than driven
    ///
    /// A line reset first (a select is only honored from the reset state) and at least two idle
    /// cycles, then the 8-bit write request for DP register `0x0C`, then five bits of
    /// turnaround-and-acknowledge, then the 32-bit address with even parity.
    ///
    /// **Those five bits are the whole difficulty, and getting them wrong is silent.** Nobody
    /// drives an acknowledge here, but the DP still expects the line HANDED OVER -- so a host that
    /// keeps driving is not merely redundant, it is clocking the DP's state machine through a phase
    /// the protocol says belongs to the other side, and the port never comes out of it. That is why
    /// this uses `DAP_SWD_Sequence`, whose phases can release SWDIO, and not `DAP_SWJ_Sequence`,
    /// which can only ever drive. Built from the driving primitive alone the selection leaves an
    /// RP2040 answering nothing at all -- indistinguishable, from the host, from a part that ignored
    /// it.
    ///
    /// The `DPIDR` read that follows is not a formality: it is the only evidence the intended port
    /// is listening, and until it answers the bus is indistinguishable from one where every port is
    /// still tristated. **Check the value before powering the port up** -- on a part whose candidate
    /// ports include a rescue DP, a debug power-up request is a chip reset.
    ///
    /// Returns that `DPIDR`.
    pub fn select_multidrop_target(&mut self, target_id: u32) -> Result<u32, DapError> {
        use proto::SwdPhase;
        const SELECT_REQUEST: u8 = 0x99;

        self.ports.line_reset(Some(target_id));
        self.command(&proto::swj_sequence(51, &[0xff; 7]))?;
        self.command(&proto::swj_sequence(8, &[0x00]))?;

        let mut data = target_id.to_le_bytes().to_vec();
        data.push(u8::from(target_id.count_ones() % 2 == 1));
        self.command(&proto::swd_sequence(&[
            SwdPhase::Out { cycles: 8, data: &[SELECT_REQUEST] },
            SwdPhase::In { cycles: 5 },
            SwdPhase::Out { cycles: 33, data: &data },
        ]))?;

        self.read_idcode()
    }

    /// Reads the Debug Port `IDCODE` (`DPIDR`) -- the first transaction after connecting,
    /// and the proof the link is alive.
    pub fn read_idcode(&mut self) -> Result<u32, DapError> {
        self.read_dp(0x0)
    }

    /// Writes `DAPABORT` to the DP ABORT register, aborting a stalled AP transaction. An AP
    /// transaction interrupted by a target reset mid-transfer survives even a line reset and
    /// leaves the DP answering WAIT to everything -- including the post-connect `DPIDR` read.
    /// The ABORT register is the architected way out (the DP accepts it while stalled); call
    /// this when a fresh connect sees a persistent WAIT, then retry.
    pub fn abort_stalled_transaction(&mut self) -> Result<(), DapError> {
        self.write_dp(0x0, 0x1)
    }

    /// Powers up the debug and system domains and configures the MEM-AP for 32-bit
    /// access. Call once after connecting, before any memory access.
    ///
    /// The session gives both power requests back when it ends ([`release`](Self::release)), so
    /// `CTRL/STAT` is read once first, to learn what the port held.
    pub fn init_mem(&mut self) -> Result<(), DapError> {
        self.init_mem_select(0x0000_0000)
    }

    /// [`init_mem`](Self::init_mem) with a caller-supplied DP `SELECT` value -- an ADIv6 DP
    /// addresses its MEM-AP by base ADDRESS (plus the AP's register-file offset) instead of the
    /// ADIv5 `APSEL` field, e.g. `0x2d00` for the RP2350's core-0 AP at `0x2000` + the MEM-AP
    /// register file at `0xd00`.
    pub fn init_mem_select(&mut self, select: u32) -> Result<(), DapError> {
        self.write_dp(0x0, 0x0000_001e)?;
        self.write_dp(0x8, select)?;
        self.write_dp(0x4, 0x5000_0000)?;
        for _ in 0..128 {
            if self.read_dp(0x4)? & 0xa000_0000 == 0xa000_0000 {
                return self.write_ap(0x0, CSW_WORD);
            }
        }
        Err(DapError::Timeout("debug power-up"))
    }

    /// Configures the selected MEM-AP for 32-bit memory access: the last step of
    /// [`init_mem_select`](Self::init_mem_select), for a caller that has made its own debug power
    /// request and selected the AP itself.
    pub fn configure_mem_ap(&mut self) -> Result<(), DapError> {
        self.write_ap(0x0, CSW_WORD)
    }

    /// Configures the probe's transfer handling: `wait_retry` is how many times it retries a
    /// transfer answered `WAIT` before giving up -- raise it before an operation that stalls the
    /// target's DP briefly (a reset catch, a slow flash helper).
    pub fn configure_transfers(&mut self, idle_cycles: u8, wait_retry: u16, match_retry: u16) -> Result<(), DapError> {
        self.command(&proto::transfer_configure(idle_cycles, wait_retry, match_retry))?;
        Ok(())
    }

    /// Sets the SWD turnaround period and data-phase behaviour ([`proto::swd_configure`]).
    ///
    /// Sent as part of [`connect_swd_at`](Self::connect_swd_at): the turnaround decides where the
    /// acknowledge bits land, so a probe left on a default that does not suit the target reports a
    /// nonsense ACK for a transfer the target answered correctly.
    pub fn configure_swd(&mut self, turnaround: u8, data_phase: bool) -> Result<(), DapError> {
        self.command(&proto::swd_configure(turnaround, data_phase))?;
        Ok(())
    }

    /// Reads a 32-bit word from target memory through the MEM-AP. A CMSIS-DAP
    /// `DAP_Transfer` resolves the posted AP read itself, so the DRW read returns the
    /// data directly.
    pub fn read_word(&mut self, address: u32) -> Result<u32, DapError> {
        self.write_ap(0x4, address)?;
        self.read_ap(0xc)
    }

    /// Writes a 32-bit word to target memory through the MEM-AP.
    pub fn write_word(&mut self, address: u32, value: u32) -> Result<(), DapError> {
        self.write_ap(0x4, address)?;
        self.write_ap(0xc, value)
    }

    /// Reads one byte from target memory -- a true 8-bit bus access, which registers with
    /// byte-access semantics require (e.g. the SAMD21 GCLK's ID-indexed read windows, where a
    /// 32-bit access would clobber neighboring registers). Switches the MEM-AP CSW to byte size
    /// for the access and restores the 32-bit CSW afterward, even on failure.
    pub fn read_byte(&mut self, address: u32) -> Result<u8, DapError> {
        self.write_ap(0x0, CSW_BYTE)?;
        let lanes = self.write_ap(0x4, address).and_then(|()| self.read_ap(0xc));
        self.write_ap(0x0, CSW_WORD)?;
        Ok((lanes? >> (8 * (address & 3))) as u8)
    }

    /// Writes one byte to target memory (8-bit bus access, byte-lane placed). See
    /// [`read_byte`](Self::read_byte).
    pub fn write_byte(&mut self, address: u32, value: u8) -> Result<(), DapError> {
        self.write_ap(0x0, CSW_BYTE)?;
        let put = self
            .write_ap(0x4, address)
            .and_then(|()| self.write_ap(0xc, u32::from(value) << (8 * (address & 3))));
        self.write_ap(0x0, CSW_WORD)?;
        put
    }

    /// Reads a halfword from target memory (16-bit bus access, byte-lane shifted). See
    /// [`read_byte`](Self::read_byte).
    pub fn read_halfword(&mut self, address: u32) -> Result<u16, DapError> {
        self.write_ap(0x0, CSW_HALF)?;
        let lanes = self.write_ap(0x4, address).and_then(|()| self.read_ap(0xc));
        self.write_ap(0x0, CSW_WORD)?;
        Ok((lanes? >> (8 * (address & 2))) as u16)
    }

    /// Writes a halfword to target memory (16-bit bus access) -- e.g. a 16-bit peripheral data
    /// register a 32-bit write would overshoot. See [`read_byte`](Self::read_byte).
    pub fn write_halfword(&mut self, address: u32, value: u16) -> Result<(), DapError> {
        self.write_ap(0x0, CSW_HALF)?;
        let put = self
            .write_ap(0x4, address)
            .and_then(|()| self.write_ap(0xc, u32::from(value) << (8 * (address & 2))));
        self.write_ap(0x0, CSW_WORD)?;
        put
    }

    /// Halts the processor core.
    pub fn halt(&mut self) -> Result<(), DapError> {
        self.write_word(DHCSR, DBGKEY | C_DEBUGEN | C_HALT)
    }

    /// Resumes the processor core from a halt.
    pub fn resume(&mut self) -> Result<(), DapError> {
        self.write_word(DHCSR, DBGKEY | C_DEBUGEN)
    }

    /// Single-steps one instruction; the core must already be halted. Interrupts (PendSV,
    /// SysTick, external) are masked across the step so it advances the program rather than
    /// entering a pending handler.
    ///
    /// Per the Armv6-M ARM (DDI0419E, C1.5 Debug event behavior), `C_MASKINTS` must be set in a
    /// write SEPARATE from the one that clears `C_HALT` -- changing `C_MASKINTS` while clearing
    /// `C_HALT` in a single write is UNPREDICTABLE. So this masks while still halted, then steps,
    /// then unmasks while halted again -- the last write keeps a subsequent `resume` (which
    /// clears `C_HALT`) from having to change `C_MASKINTS` in the same write, which would itself
    /// be UNPREDICTABLE.
    pub fn step(&mut self) -> Result<(), DapError> {
        self.write_word(FP_CTRL, 0b10)?;
        self.write_word(DHCSR, DBGKEY | C_DEBUGEN | C_HALT | C_MASKINTS)?;
        self.write_word(DHCSR, DBGKEY | C_DEBUGEN | C_STEP | C_MASKINTS)?;
        self.poll_dhcsr(S_HALT, "core halt")?;
        self.write_word(DHCSR, DBGKEY | C_DEBUGEN | C_HALT)?;
        self.write_word(FP_CTRL, 0b11)
    }

    /// Returns whether the core is currently halted.
    pub fn is_halted(&mut self) -> Result<bool, DapError> {
        Ok(self.read_word(DHCSR)? & S_HALT != 0)
    }

    /// Reads a core register by its DCRSR selector: 0-15 are `r0`-`r15`, 16 is `xPSR`.
    /// The core must be halted.
    pub fn read_core_reg(&mut self, selector: u8) -> Result<u32, DapError> {
        self.write_word(DCRSR, u32::from(selector))?;
        self.poll_dhcsr(S_REGRDY, "register transfer")?;
        self.read_word(DCRDR)
    }

    /// Writes a core register by its DCRSR selector. The core must be halted.
    pub fn write_core_reg(&mut self, selector: u8, value: u32) -> Result<(), DapError> {
        self.write_word(DCRDR, value)?;
        self.write_word(DCRSR, u32::from(selector) | DCRSR_WRITE)?;
        self.poll_dhcsr(S_REGRDY, "register transfer")
    }

    /// Whether the core has been reset since this was last called -- DHCSR's `S_RESET_ST`.
    ///
    /// # This is the only party that can confirm a reset, and it CLEARS ON READ
    ///
    /// No reset command reports what the target did. `DAP_ResetTarget` reports whether the PROBE
    /// ran a sequence, and `DAP_SWJ_Pins` reports SENSED pin levels, which on an open-drain or
    /// level-shifted reset line need not follow what was commanded. Both can report success over a
    /// target that never moved, and `DAP_SWJ_Pins` can report no movement over one that did.
    /// `S_RESET_ST` is set by the CORE, so it answers the question the others only appear to.
    ///
    /// The bit is sticky and **clears when read**, which makes the calling order load-bearing: call
    /// this once BEFORE the reset attempt to consume any reset already latched (power-on latches
    /// one), then once after. Reading only afterwards cannot tell your reset from that one.
    ///
    /// Requires halting debug to have been enabled -- DHCSR is readable regardless, but a target
    /// whose debug power domain has just been reset may need the connect re-established first.
    pub fn took_reset(&mut self) -> Result<bool, DapError> {
        Ok(self.read_word(DHCSR)? & S_RESET_ST != 0)
    }

    /// Polls DHCSR until `flag` is set (used for S_HALT after a step and S_REGRDY after
    /// a core-register transfer).
    fn poll_dhcsr(&mut self, flag: u32, what: &'static str) -> Result<(), DapError> {
        for _ in 0..128 {
            if self.read_word(DHCSR)? & flag != 0 {
                return Ok(());
            }
        }
        Err(DapError::Timeout(what))
    }

    /// Resets the core (SYSRESETREQ) and resumes it, so it restarts from the reset
    /// vector -- the run step after flashing a fresh image.
    pub fn reset_and_run(&mut self) -> Result<(), DapError> {
        let _ = self.write_word(AIRCR, AIRCR_SYSRESETREQ);
        self.resume()
    }

    /// Arms halting debug and the reset VECTOR CATCH (`DEMCR.VC_CORERESET`, Armv6-M ARM
    /// DDI0419 C1.6 debug support): the next core reset -- from any source -- halts at the
    /// reset vector before the first instruction runs. Disarm with
    /// [`Dap::disarm_reset_catch`] once caught, or later resets keep halting.
    pub fn arm_reset_catch(&mut self) -> Result<(), DapError> {
        self.write_word(DHCSR, DBGKEY | C_DEBUGEN)?;
        self.write_word(DEMCR, VC_CORERESET)
    }

    /// Disarms the reset vector catch, so subsequent resets boot freely.
    pub fn disarm_reset_catch(&mut self) -> Result<(), DapError> {
        self.write_word(DEMCR, 0)
    }

    /// Waits (a bounded poll) for the core to report halted.
    pub fn wait_halted(&mut self) -> Result<(), DapError> {
        self.poll_dhcsr(S_HALT, "core halt")
    }

    /// Resets the core and CATCHES it halted at the reset vector, before the first
    /// instruction runs -- the attach for a target whose RUNNING firmware defeats a plain
    /// halt request, e.g. an armed watchdog resetting straight through one. The catch is
    /// disarmed again before returning, so a later [`Dap::reset_and_run`] boots freely.
    ///
    /// The arm happens under the probe's `nRESET` when the line works (the core is held --
    /// nothing runs, so nothing can race the arm-and-release); a probe with no reset line
    /// wired falls through to racing arm+`SYSRESETREQ` rounds. A family whose debug unit
    /// parks the core after an external reset needs its device-specific release instead
    /// (the SAM D21's cold-plugging reset extension lives in `lamella-cmsis-dap-sam`).
    pub fn reset_and_halt(&mut self) -> Result<(), DapError> {
        let _ = self.set_reset(true);
        let armed_held = self.arm_reset_catch().is_ok();
        let _ = self.set_reset(false);
        if armed_held && self.poll_dhcsr(S_HALT, "reset catch").is_ok() {
            return self.disarm_reset_catch();
        }
        for _ in 0..8 {
            if self.arm_reset_catch().is_ok() {
                let _ = self.write_word(AIRCR, AIRCR_SYSRESETREQ);
                if self.poll_dhcsr(S_HALT, "reset catch").is_ok() {
                    return self.disarm_reset_catch();
                }
            }
        }
        Err(DapError::Timeout("reset catch"))
    }

    /// Drives the target reset line (`nRESET`) via `DAP_SWJ_Pins`: `assert = true` holds the core in
    /// reset (drives the line low), `false` releases it (drives it high). Some probes -- the MCU-Link
    /// among them -- assert nRESET while idle, holding the target stopped even after a good SWD
    /// attach; releasing it lets the core run again (or, with halting debug already armed, boot
    /// straight into a halt). Waits up to 100 ms for the line to settle.
    pub fn set_reset(&mut self, assert: bool) -> Result<u8, DapError> {
        self.swj_pins(if assert { 0 } else { proto::PIN_NRESET }, proto::PIN_NRESET, 100_000)
    }

    /// Releases the target from reset with SWCLK held low -- the SAM "reset extension" -- so the
    /// application never runs and never takes the SWD pins.
    ///
    /// # Why this is not the same as asserting and releasing nRESET
    ///
    /// [`set_reset`](Self::set_reset) leaves a race. Releasing nRESET starts the application, and a
    /// debugger then has to reach the DP before that application reconfigures the pins it is trying
    /// to attach through. On a part whose firmware repurposes SWCLK or SWDIO the window is a few
    /// instructions wide, so the attach succeeds intermittently or not at all, and the failure is
    /// indistinguishable from bad wiring.
    ///
    /// SAM parts sample SWCLK as reset is released: held low, the device enters debug rather than
    /// starting the application, and there is no window to lose. Both edges are driven with a ZERO
    /// settle time deliberately -- a wait here spends the very interval the sequence exists to
    /// close.
    ///
    /// This leaves SWCLK driven low. The switch sequence that
    /// [`connect_swd`](Self::connect_swd) sends drives it again, so follow this with a connect;
    /// [`connect_swd_under_reset_at`](Self::connect_swd_under_reset_at) is the two together.
    pub fn reset_extension(&mut self) -> Result<(), DapError> {
        let lines = proto::PIN_NRESET | proto::PIN_SWCLK;
        self.swj_pins(0, lines, 0)?;
        self.swj_pins(proto::PIN_NRESET, lines, 0)?;
        Ok(())
    }

    /// [`connect_swd_at`](Self::connect_swd_at) preceded by a
    /// [`reset_extension`](Self::reset_extension), for a target whose application would otherwise
    /// take the SWD pins before the connect lands.
    pub fn connect_swd_under_reset_at(&mut self, clock_hz: u32) -> Result<(), DapError> {
        self.connect_port(Port::Swd)?;
        self.reset_extension()?;
        self.connect_swd_at(clock_hz)
    }

    /// Drives the SWJ pins named in `select` to the levels in `output`, waits up to `wait_us` for
    /// them to settle, and returns the read-back of ALL pins (`DAP_SWJ_Pins`).
    /// [`set_reset`](Self::set_reset) is this restricted to nRESET.
    ///
    /// The general form matters for diagnostics. Reading pins alone cannot tell a connected line
    /// from a disconnected one, nor establish that the probe's level shifters are enabled -- for
    /// that you must DRIVE a line and observe that it moved. Driving SWDIO low against a target's
    /// pull-up is the test: it succeeds only if the probe is really driving.
    pub fn swj_pins(&mut self, output: u8, select: u8, wait_us: u32) -> Result<u8, DapError> {
        let reply = self.command(&proto::swj_pins(output, select, wait_us))?;
        Ok(reply.get(1).copied().unwrap_or(0))
    }

    /// Sets hardware breakpoint comparator 0 at a code `address`: the core halts when its
    /// PC reaches that instruction.
    ///
    /// The comparator layout depends on which revision of the breakpoint unit the part implements,
    /// so `FP_CTRL.REV` is read first. [`lamella_probe_core::cortex_m::comparator`] encodes the
    /// word, and is the single place that knows either layout.
    pub fn set_breakpoint(&mut self, address: u32) -> Result<(), DapError> {
        let (revision, capacity) = self.fpb_facts()?;
        if capacity == 0 {
            return Err(DapError::Device("breakpoint unit reports no comparators"));
        }
        self.write_word(FP_CTRL, FP_CTRL_KEY | FP_CTRL_ENABLE)?;
        self.write_word(FP_COMP0, cortex_m::comparator(revision, address))
    }

    /// Reads `FP_CTRL` once and returns both facts it carries: which comparator layout this part
    /// implements, and how many comparators it has.
    ///
    /// One read for both, because they live in one register and a caller needs both. A reserved
    /// revision is refused rather than guessed, for the reason on
    /// [`lamella_probe_core::cortex_m::fpb_revision`]: a comparator written in the wrong layout
    /// arms a breakpoint somewhere else instead of failing.
    fn fpb_facts(&mut self) -> Result<(cortex_m::FpbRevision, usize), DapError> {
        let fp_ctrl = self.read_word(FP_CTRL)?;
        let revision = match fp_ctrl >> 28 {
            0 => cortex_m::FpbRevision::V1,
            1 => cortex_m::FpbRevision::V2,
            _ => {
                return Err(DapError::Device(
                    "unknown FP_CTRL.REV -- breakpoint unit not recognized",
                ));
            }
        };
        Ok((revision, cortex_m::fpb_num_code(fp_ctrl) as usize))
    }

    /// Disables hardware breakpoint comparator 0.
    pub fn clear_breakpoint(&mut self) -> Result<(), DapError> {
        self.write_word(FP_COMP0, 0)
    }

    /// Replaces every hardware breakpoint with `addresses`, driving every comparator the unit
    /// reports and clearing the ones `addresses` does not name.
    ///
    /// **More addresses than the unit has comparators is an ERROR, not a truncation.** This drove a
    /// fixed four and indexed `addresses` with `get`, so a caller asking for more got four armed and
    /// silence about the rest.
    pub fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), DapError> {
        let (revision, capacity) = self.fpb_facts()?;
        if addresses.len() > capacity {
            return Err(DapError::Device(
                "more breakpoints requested than the breakpoint unit has comparators",
            ));
        }
        let enable = if addresses.is_empty() { FP_CTRL_KEY } else { FP_CTRL_KEY | FP_CTRL_ENABLE };
        self.write_word(FP_CTRL, enable)?;
        for i in 0..capacity {
            let comp =
                addresses.get(i).map_or(0, |&address| cortex_m::comparator(revision, address));
            self.write_word(FP_COMP0 + i as u32 * 4, comp)?;
        }
        Ok(())
    }

    /// Invokes the function at `addr` on the core and returns its `r0` -- the standard debugger technique
    /// for calling a target routine (e.g. an on-chip ROM or flash helper). Sets up an ARM call frame:
    /// `args` in r0-r3 (up to four used), a scratch stack at `frame.sp`, and LR pointing at a two-halfword
    /// `BKPT` planted at `frame.trap`; when the callee returns to LR it executes the `BKPT`, which -- with
    /// halting debug enabled -- raises a debug halt rather than a fault, and this catches it. Core-agnostic
    /// (the planted `BKPT` is the return catch, so it needs no chip-specific breakpoint unit) and it reuses
    /// only the already-verified halt/register/resume primitives.
    ///
    /// The caller supplies `frame.sp`/`frame.trap` because they are addresses in the target's RAM; the trap
    /// word is clobbered. It must also ensure no hardware breakpoint is armed inside the callee, which would
    /// halt it before the return trap. Core state is disrupted -- reset the core afterward to run normally.
    pub fn call_target(&mut self, addr: u32, args: &[u32], frame: &CallFrame) -> Result<u32, DapError> {
        self.halt()?;
        self.write_word(frame.trap, 0xbe00_be00)?;
        for i in 0..4u8 {
            self.write_core_reg(i, args.get(i as usize).copied().unwrap_or(0))?;
        }
        self.write_core_reg(13, frame.sp)?;
        self.write_core_reg(14, frame.trap | 1)?;
        self.write_core_reg(15, addr)?;
        self.write_core_reg(16, 0x0100_0000)?;
        self.resume()?;
        for _ in 0..frame.poll_tries {
            if self.is_halted()? {
                return self.read_core_reg(0);
            }
        }
        Err(DapError::Timeout("call_target: the callee did not return"))
    }

    /// Reads a DP register, keeping what `CTRL/STAT` held the first time the session reads it on a port.
    fn read_dp(&mut self, reg: u8) -> Result<u32, DapError> {
        let word = self.transfer_read(proto::dp_read(reg))?;
        if reg == DP_CTRL_STAT && self.ports.at_ctrl_stat() {
            self.ports.read_ctrl_stat(word);
        }
        Ok(word)
    }

    /// Writes a DP register, keeping what a release needs to give back a power request: `SELECT` as
    /// written, and for `CTRL/STAT` the word written and what the port held before the session's first
    /// write there. That costs one read, where the session has not read it already.
    fn write_dp(&mut self, reg: u8, value: u32) -> Result<(), DapError> {
        let ctrl_stat = reg == DP_CTRL_STAT && self.ports.at_ctrl_stat();
        if ctrl_stat && self.ports.here().is_none() {
            let found = self.transfer_read(proto::dp_read(DP_CTRL_STAT))?;
            self.ports.read_ctrl_stat(found);
        }
        let written = self.transfer_write(proto::dp_write(reg), value);
        if reg == DP_SELECT {
            self.ports.select = written.is_ok().then_some(value);
        } else if ctrl_stat && let Some(requests) = self.ports.here() {
            requests.written = Some(value);
        }
        written
    }
    fn read_ap(&mut self, reg: u8) -> Result<u32, DapError> {
        self.transfer_read(proto::ap_read(reg))
    }
    fn write_ap(&mut self, reg: u8, value: u32) -> Result<(), DapError> {
        self.transfer_write(proto::ap_write(reg), value)
    }

    /// Issues one read transfer and returns its data.
    fn transfer_read(&mut self, request: u8) -> Result<u32, DapError> {
        let reply = self.command(&proto::transfer_one(request, None))?;
        let parsed = proto::parse_read(reply);
        let parsed = self.decoded(parsed)?;
        match parsed.ack {
            Ack::Ok => Ok(parsed.data.unwrap_or(0)),
            other => Err(DapError::Ack(other)),
        }
    }

    /// Issues one write transfer.
    fn transfer_write(&mut self, request: u8, value: u32) -> Result<(), DapError> {
        let reply = self.command(&proto::transfer_one(request, Some(value)))?;
        let parsed = proto::parse_read(reply);
        match self.decoded(parsed)?.ack {
            Ack::Ok => Ok(()),
            other => Err(DapError::Ack(other)),
        }
    }
}

/// **A session that ends without a [`release`](Dap::release) still gives back the power requests it
/// raised,** as a release does, because most sessions end this way: a flash write or a debug session
/// powers a port up, hands the target back, and drops the probe. Nothing else is sent, so the probe is
/// not disconnected, and a session that raised no request sends nothing at all.
impl<T: Transport> Drop for Dap<T> {
    fn drop(&mut self) {
        self.give_back();
    }
}

impl From<Ack> for lamella_probe_core::Ack {
    fn from(ack: Ack) -> Self {
        match ack {
            Ack::Ok => lamella_probe_core::Ack::Ok,
            Ack::Wait => lamella_probe_core::Ack::Wait,
            Ack::Fault => lamella_probe_core::Ack::Fault,
            Ack::NoAck => lamella_probe_core::Ack::NoAck,
            Ack::Unknown(value) => lamella_probe_core::Ack::Unknown(value),
        }
    }
}

impl From<proto::ProtoError> for lamella_probe_core::ProbeError {
    fn from(error: proto::ProtoError) -> Self {
        lamella_probe_core::ProbeError::Protocol(format!("{error:?}"))
    }
}

impl From<DapError> for lamella_probe_core::ProbeError {
    fn from(error: DapError) -> Self {
        use lamella_probe_core::ProbeError as P;
        match error {
            DapError::Transport(e) => P::Transport(e.to_string()),
            DapError::Proto(e) => P::Protocol(format!("{e:?}")),
            DapError::Unexpected { expected, got } => {
                P::Protocol(format!("probe echoed command {got:#04x}, expected {expected:#04x}"))
            }
            DapError::Ack(ack) => P::Ack(ack.into()),
            DapError::Timeout(what) => P::Timeout(what),
            DapError::Device(what) => P::Device(what),
            refusal @ (DapError::Unsupported { .. } | DapError::Status { .. }) => {
                P::Protocol(refusal.to_string())
            }
        }
    }
}

/// The CMSIS-DAP probe as a raw ADIv5 DP/AP accessor -- the low-level seam.
///
/// Everything above this (MEM-AP memory access, Cortex-M run control) lives ONCE in
/// [`lamella_probe_core::ArmDap`] and is shared with every other low-level probe family, so an
/// FTDI-MPSSE JTAG probe gets it for free by implementing this trait alone.
impl<T: Transport> lamella_probe_core::DapAccess for Dap<T> {
    fn connect(&mut self) -> Result<(), lamella_probe_core::ProbeError> {
        Ok(self.connect_swd()?)
    }
    fn stopped_answering(&self) -> Option<String> {
        self.stopped.as_deref().map(lamella_probe_core::probe_stopped_answering)
    }

    fn read_dp(&mut self, address: u8) -> Result<u32, lamella_probe_core::ProbeError> {
        Ok(Dap::read_dp(self, address)?)
    }

    fn write_dp(&mut self, address: u8, value: u32) -> Result<(), lamella_probe_core::ProbeError> {
        Ok(Dap::write_dp(self, address, value)?)
    }

    fn read_ap(&mut self, address: u8) -> Result<u32, lamella_probe_core::ProbeError> {
        Ok(Dap::read_ap(self, address)?)
    }

    fn write_ap(&mut self, address: u8, value: u32) -> Result<(), lamella_probe_core::ProbeError> {
        Ok(Dap::write_ap(self, address, value)?)
    }

    fn set_reset(&mut self, assert: bool) -> Result<u8, lamella_probe_core::ProbeError> {
        Ok(Dap::set_reset(self, assert)?)
    }

    /// A CMSIS-DAP probe CAN hold `SWCLK` low across the release, so this is
    /// [`Dap::reset_extension`] and the answer is `true`.
    ///
    /// `true` says the two `DAP_SWJ_Pins` commands were issued and accepted, which is the
    /// strongest claim available here and is deliberately not a claim about the pins themselves:
    /// the readback that command returns is not a reliable witness. Measured on an nEDBG, it came
    /// back `0x83` in BOTH phases, identically, 9 runs, while the target's own `S_RESET_ST` showed
    /// it had been reset every time -- so a level check here would report failure on a probe that
    /// had just done the job.
    fn reset_extension(&mut self) -> Result<bool, lamella_probe_core::ProbeError> {
        Dap::reset_extension(self)?;
        Ok(true)
    }

    /// A CMSIS-DAP probe sends the wake as `DAP_SWJ_Sequence` packets and nothing else, so the
    /// answer is `true`; see [`Dap::connect_swd_from_dormant`] for the sequence.
    fn wake_from_dormant(&mut self) -> Result<bool, lamella_probe_core::ProbeError> {
        self.wake_swd_from_dormant()?;
        Ok(true)
    }

    /// Streams the values with `DAP_TransferBlock`, chunked to the probe's packet. The MEM-AP's
    /// 1 KB `TAR` auto-increment window is NOT handled here -- that is the caller's (MEM-AP) concern;
    /// this is purely "write these values to one AP register in as few round-trips as possible".
    fn write_ap_block(
        &mut self,
        address: u8,
        values: &[u32],
    ) -> Result<(), lamella_probe_core::ProbeError> {
        for chunk in values.chunks(self.words_per_packet()) {
            let reply = self.command(&proto::transfer_block_write(proto::ap_write(address), chunk))?;
            let parsed = proto::parse_block_write(reply);
            let (done, ack) = self.decoded(parsed)?;
            if ack != Ack::Ok || done as usize != chunk.len() {
                return Err(lamella_probe_core::ProbeError::Ack(ack.into()));
            }
        }
        Ok(())
    }

    /// The read counterpart of [`write_ap_block`](Self::write_ap_block), streaming straight into the
    /// caller's buffer so a bulk read allocates nothing at any layer.
    fn read_ap_block_into(
        &mut self,
        address: u8,
        out: &mut [u32],
    ) -> Result<(), lamella_probe_core::ProbeError> {
        let per_packet = self.words_per_packet();
        let mut remaining = out;
        while !remaining.is_empty() {
            let batch = remaining.len().min(per_packet);
            let reply =
                self.command(&proto::transfer_block_read(proto::ap_read(address), batch as u16))?;
            let parsed = proto::parse_block_read(reply, &mut remaining[..batch]);
            let (done, ack) = self.decoded(parsed)?;
            if ack != Ack::Ok || done as usize != batch {
                return Err(lamella_probe_core::ProbeError::Ack(ack.into()));
            }
            remaining = &mut remaining[batch..];
        }
        Ok(())
    }
}

/// Test scaffolding for the probe protocol, shared by this crate's own tests and the device-specific
/// extension crates (`lamella-cmsis-dap-sam`, `lamella-cmsis-dap-nrf`), to which it is exposed behind the
/// `test-util` feature.
#[cfg(any(test, feature = "test-util"))]
pub mod testing {
    use crate::{Transport, TransportError};
    use std::collections::VecDeque;

    /// A [`Transport`] that returns canned reply packets and records every packet sent, so a test
    /// can drive a `Dap` against scripted probe replies and assert on the bytes it emitted. Read the
    /// log of sent packets through `Dap::transport`.
    pub struct Mock {
        replies: VecDeque<Vec<u8>>,
        /// Every packet written to the probe, in order.
        pub sent: Vec<Vec<u8>>,
    }

    impl Mock {
        /// Creates a mock that replies with `replies` in order.
        pub fn new(replies: Vec<Vec<u8>>) -> Mock {
            Mock {
                replies: replies.into(),
                sent: Vec::new(),
            }
        }
    }

    impl Transport for Mock {
        fn write_packet(&mut self, data: &[u8]) -> Result<(), TransportError> {
            self.sent.push(data.to_vec());
            Ok(())
        }
        fn read_packet(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            let r = self
                .replies
                .pop_front()
                .ok_or_else(|| TransportError("no canned reply".into()))?;
            buf[..r.len()].copy_from_slice(&r);
            Ok(r.len())
        }
    }

    /// Builds a reply packet: a command id `id` followed by `rest`.
    pub fn echo(id: u8, rest: &[u8]) -> Vec<u8> {
        let mut v = vec![id];
        v.extend_from_slice(rest);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{Mock, echo};
    use super::*;
    use lamella_probe_core::DapAccess;

    /// A transfer the chip did not accept is said in the probe layer's own words, one sentence for
    /// each answer, whichever crate reports it: never "transfer not acknowledged" or the answer's
    /// name in the protocol.
    #[test]
    fn a_refused_transfer_reads_as_the_probe_layers_words() {
        for ack in [Ack::Ok, Ack::Wait, Ack::Fault, Ack::NoAck, Ack::Unknown(5)] {
            let said = DapError::Ack(ack).to_string();
            assert_eq!(said, lamella_probe_core::ProbeError::Ack(ack.into()).to_string());
            assert!(!said.contains("acknowledged") && !said.contains(&format!("{ack:?}")), "{said}");
        }
    }

    /// A `DAP_TransferBlock` read reply: the command byte, the completed count, an OK acknowledge,
    /// then one little-endian word per completed transfer.
    fn block_reply(words: &[u32]) -> Vec<u8> {
        let mut v = vec![proto::cmd::TRANSFER_BLOCK];
        v.extend_from_slice(&(words.len() as u16).to_le_bytes());
        v.push(0x01);
        for word in words {
            v.extend_from_slice(&word.to_le_bytes());
        }
        v
    }

    /// A block read LONGER THAN ONE PROBE PACKET must land every word in its own slot, in order,
    /// across the packet boundary.
    ///
    /// This is the bulk path every flash program and verify rides, and nothing exercised
    /// it: an off-by-one in the chunking would corrupt a deploy while every unit test stayed green,
    /// and the first instrument to notice would be a flash verify failing on real silicon.
    /// `DAP_ResetTarget` answers `Status | Execute`, and a caller that reads only the status
    /// learns nothing about whether a target moved. `command` already refuses a non-OK status, so
    /// what these pin is the DISTINCTION the second byte carries.
    #[test]
    fn reset_target_reports_whether_a_vendor_sequence_ran() {
        let mut dap = Dap::new(Mock::new(vec![echo(proto::cmd::RESET_TARGET, &[0x00, 0x01])]));
        assert!(dap.reset_target().unwrap(), "Execute bit 0 set means a vendor sequence ran");

        let mut dap = Dap::new(Mock::new(vec![echo(proto::cmd::RESET_TARGET, &[0x00, 0x00])]));
        assert!(!dap.reset_target().unwrap(), "Execute clear means the probe performed no sequence");
    }

    /// The reset extension differs from a plain reset in exactly one respect -- SWCLK is SELECTED
    /// and driven LOW across the release of nRESET -- and that one difference IS the mechanism: it
    /// is what stops the application running. A test that checked only nRESET would pass just as
    /// happily on `set_reset`, which does not.
    /// The same sequence reached through the SEAM rather than through the inherent method, which is
    /// the way every chip driver and flash route gets to it.
    ///
    /// `DapAccess::reset_extension` has a DEFAULT BODY -- an nRESET pulse answering `Ok(false)` --
    /// so deleting this probe's override compiles, keeps every other test green, and silently
    /// downgrades a probe that can hold SWCLK into one that says it cannot. Nothing but this
    /// notices.
    #[test]
    fn the_seam_member_reaches_the_real_sequence_rather_than_the_trait_default() {
        use lamella_probe_core::DapAccess;

        let mut dap = Dap::new(Mock::new(vec![
            echo(proto::cmd::SWJ_PINS, &[0x00]),
            echo(proto::cmd::SWJ_PINS, &[proto::PIN_NRESET]),
        ]));
        assert!(
            DapAccess::reset_extension(&mut dap).unwrap(),
            "a CMSIS-DAP probe CAN hold SWCLK low, so the seam must answer true"
        );

        let lines = proto::PIN_NRESET | proto::PIN_SWCLK;
        let sent = &dap.transport().sent;
        assert_eq!(sent.len(), 2, "the default's pulse would be two DAP_SWJ_Pins frames too");
        assert_eq!(sent[0][2], lines, "both lines selected, driven low");
        assert_eq!(sent[1][2], lines, "and still both across the release");
        assert_eq!(sent[1][1], proto::PIN_NRESET, "nRESET high, SWCLK still low");
    }

    #[test]
    fn reset_extension_holds_swclk_low_across_the_release_of_nreset() {
        let mut dap = Dap::new(Mock::new(vec![
            echo(proto::cmd::SWJ_PINS, &[0x00]),
            echo(proto::cmd::SWJ_PINS, &[proto::PIN_NRESET]),
        ]));
        dap.reset_extension().unwrap();

        let sent = &dap.transport().sent;
        assert_eq!(sent.len(), 2, "the sequence is two frames: drive both low, then release nRESET");

        let lines = proto::PIN_NRESET | proto::PIN_SWCLK;
        assert_eq!(sent[0], vec![proto::cmd::SWJ_PINS, 0x00, lines, 0, 0, 0, 0]);
        assert_eq!(sent[1], vec![proto::cmd::SWJ_PINS, proto::PIN_NRESET, lines, 0, 0, 0, 0]);

        assert_eq!(
            sent[1][2] & proto::PIN_SWCLK,
            proto::PIN_SWCLK,
            "SWCLK must still be SELECTED when nRESET is released"
        );
        assert_eq!(
            sent[1][1] & proto::PIN_SWCLK,
            0,
            "SWCLK must still be driven LOW when nRESET is released"
        );

        for frame in sent {
            assert_eq!(&frame[3..7], &[0, 0, 0, 0], "the settle time must be zero");
        }
    }

    /// A probe that does not implement the command replies `0xFF`, and there is no capability bit
    /// to have checked beforehand -- so the refusal must arrive as `Unsupported` and not as a
    /// timeout naming something else.
    #[test]
    fn reset_target_reports_an_unimplemented_probe_as_unsupported() {
        let mut dap = Dap::new(Mock::new(vec![vec![proto::INVALID_COMMAND]]));
        match dap.reset_target() {
            Err(DapError::Unsupported { command }) => {
                assert_eq!(command, proto::cmd::RESET_TARGET);
            }
            other => panic!("an unimplemented DAP_ResetTarget must be Unsupported, got {other:?}"),
        }
    }

    #[test]
    fn block_read_spans_packets_and_preserves_order() {
        const PER_PACKET: usize = 14;
        const TOTAL: usize = 20;

        let expected: Vec<u32> = (0..TOTAL as u32).map(|i| 0xa000_0000 + i).collect();
        let replies = vec![block_reply(&expected[..PER_PACKET]), block_reply(&expected[PER_PACKET..])];

        let mut dap = Dap::new(Mock::new(replies));
        let mut out = [0u32; TOTAL];
        dap.read_ap_block_into(0x0c, &mut out).unwrap();

        assert_eq!(out.to_vec(), expected, "words must arrive in order across the packet boundary");

        let sent = &dap.transport().sent;
        assert_eq!(sent.len(), 2, "20 words is two packets");
        assert_eq!(sent[0], proto::transfer_block_read(proto::ap_read(0x0c), PER_PACKET as u16).to_vec());
        assert_eq!(
            sent[1],
            proto::transfer_block_read(proto::ap_read(0x0c), (TOTAL - PER_PACKET) as u16).to_vec()
        );
    }

    /// `TAR` IS WRITTEN ONCE PER 1 KB MEM-AP WINDOW, NOT ONCE PER PROBE PACKET -- asserted at a
    /// window EDGE, where the two rules disagree about how many there should be.
    ///
    /// The MEM-AP auto-increments `TAR` per access and ADIv5 guarantees that only within a 1 KB
    /// window, so a bulk transfer needs a fresh `TAR` at each window start and nowhere else. The
    /// packet split underneath it is the probe's business: 14 words per 64-byte report, carrying
    /// no address at all. **The two concerns live in different crates on purpose** -- windowing in
    /// `ArmDap`, chunking in this crate's `DapAccess` impl -- so only their composition can show
    /// that neither one re-does the other's job, and that is what this drives.
    ///
    /// The existing coverage is a SAM flash page: 128 words, one `TAR`, entirely INSIDE one
    /// window. A per-packet implementation is wrong there too, but nothing pinned the crossing --
    /// which is the case where "one per window" and "one per packet" are not merely different
    /// counts but different ADDRESSES, and where a wrong `TAR` puts a word somewhere else in
    /// memory rather than merely costing a round trip.
    ///
    /// 300 words from 64 words into a window: 192 to the boundary (14 packets), then 108 (8),
    /// with exactly two `TAR` writes. Per packet it would be 22.
    #[test]
    fn a_block_crossing_a_window_writes_tar_at_each_window_start_and_nowhere_else() {
        use lamella_probe_core::{ArmDap, TargetAccess};
        const START: u32 = 0x2000_0100;
        const TOTAL: usize = 300;
        const TO_BOUNDARY: usize = 192;
        const PER_PACKET: usize = 14;

        let expected: Vec<u32> = (0..TOTAL).map(|i| START + (i * 4) as u32).collect();
        let tar_ack = || echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut replies = vec![tar_ack()];
        for chunk in expected[..TO_BOUNDARY].chunks(PER_PACKET) {
            replies.push(block_reply(chunk));
        }
        replies.push(tar_ack());
        for chunk in expected[TO_BOUNDARY..].chunks(PER_PACKET) {
            replies.push(block_reply(chunk));
        }

        let mut target = ArmDap::new(Dap::new(Mock::new(replies)));
        let mut out = [0u32; TOTAL];
        let outcome = target.read_words_into(START, &mut out);

        let sent = &target.inner().transport().sent;
        let tars: Vec<(usize, u32)> = sent
            .iter()
            .enumerate()
            .filter(|(_, p)| p[0] == proto::cmd::TRANSFER)
            .map(|(i, p)| (i, u32::from_le_bytes([p[4], p[5], p[6], p[7]])))
            .collect();
        assert_eq!(
            tars,
            vec![(0, START), (15, 0x2000_0400)],
            "one TAR per window, each at its window's first address -- and 22 of them would be the \
             per-packet rule the MEM-AP does not need"
        );
        assert_eq!(sent.len(), 24, "2 TAR writes + 14 packets + 8 packets");

        outcome.unwrap();
        assert_eq!(out.to_vec(), expected, "words must land in address order across the window edge");
    }

    /// A reply carrying more words than the caller's buffer is refused, never written past the end.
    #[test]
    fn block_read_refuses_a_reply_longer_than_the_buffer() {
        let mut out = [0u32; 2];
        let reply = block_reply(&[1, 2, 3, 4]);
        assert!(proto::parse_block_read(&reply, &mut out).is_err());
    }

    /// A PROBE THAT COMPLETES FEWER TRANSFERS THAN ASKED MUST BE AN ERROR, AND THE UNWRITTEN
    /// TAIL MUST NOT COME BACK AS DATA.
    ///
    /// This is the case the caller-provided buffer took a safety net away from, which is why it is
    /// tested at the level that now owns the guarantee. While the read returned a `Vec`, a short
    /// transfer produced a SHORT VEC and callers compared lengths -- `stlink-flash`'s verify did
    /// exactly that, on the stated grounds that a short read is a failed verify and not a shorter
    /// one. A buffer the caller sized is always full length, so that comparison is now always equal
    /// and cannot fire. `read_ap_block_into` is therefore specified to write every slot or return
    /// `Err`, and this is what holds it to that: an `Ok` here would hand back a buffer that LOOKS
    /// complete with a tail the probe never sent.
    ///
    /// The sentinel is deliberately not zero -- zero is what a fresh buffer already holds, so a
    /// test using it would pass against an implementation that wrote nothing at all.
    #[test]
    fn block_read_refuses_a_short_transfer_and_leaves_no_partial_fill() {
        const SENTINEL: u32 = 0xdead_beef;
        let mut out = [SENTINEL; 4];
        let reply = block_reply(&[0x1111_1111, 0x2222_2222]);
        let mut dap = Dap::new(Mock::new(vec![reply]));

        let result = dap.read_ap_block_into(0x0c, &mut out);

        assert!(result.is_err(), "a transfer count below the request must not be reported as success");
        assert_eq!(
            out[2..],
            [SENTINEL, SENTINEL],
            "the tail the probe never sent must not be presented as data"
        );
    }

    /// `DAP_ResetTarget` reports whether the probe HAS a device-specific reset, not merely that it
    /// answered.
    ///
    /// **THE TWO REPLIES DIFFER IN ONE BYTE AND MEAN OPPOSITE THINGS.** `Execute` 1 says the probe
    /// performed a reset sequence of its own; 0 says it has none and the caller must reach for
    /// `DAP_SWJ_Pins` instead. Both are `DAP_OK`, so a helper that returned `Result<(), _>` would
    /// report a reset that never happened -- which on a board whose application holds the SWD pins
    /// is the difference between a diagnosis and a dead end.
    #[test]
    fn reset_target_distinguishes_a_probe_that_reset_from_one_that_cannot() {
        let mut did = Dap::new(Mock::new(vec![vec![proto::cmd::RESET_TARGET, proto::DAP_OK, 1]]));
        assert!(did.reset_target().unwrap(), "Execute 1 means the probe reset the target");

        let mut cannot = Dap::new(Mock::new(vec![vec![proto::cmd::RESET_TARGET, proto::DAP_OK, 0]]));
        assert!(
            !cannot.reset_target().unwrap(),
            "Execute 0 means the probe has no reset of its own -- an answer, not a failure"
        );

        let mut terse = Dap::new(Mock::new(vec![vec![proto::cmd::RESET_TARGET, proto::DAP_OK]]));
        assert!(!terse.reset_target().unwrap());
    }

    /// The encoding is one byte, because the command takes no arguments.
    #[test]
    fn reset_target_is_a_bare_command() {
        assert_eq!(proto::reset_target(), [0x0a]);
        assert_eq!(proto::reset_target()[0], proto::cmd::RESET_TARGET);
        assert_ne!(proto::cmd::RESET_TARGET, proto::cmd::SWJ_PINS);
    }

    #[test]
    fn connect_then_read_idcode() {
        let replies = vec![
            echo(proto::cmd::CONNECT, &[Port::Swd as u8]),
            echo(proto::cmd::SWJ_CLOCK, &[0x00]),
            echo(proto::cmd::SWD_CONFIGURE, &[0x00]),
            echo(proto::cmd::TRANSFER_CONFIGURE, &[0x00]),
            vec![proto::cmd::INFO, 0x02, 0x00, 0x02],
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x77, 0x14, 0xb1, 0x0b],
        ];
        let mut dap = Dap::new(Mock::new(replies));
        dap.connect_swd().unwrap();
        assert_eq!(dap.read_idcode().unwrap(), 0x0bb1_1477);
        assert_eq!(dap.packet_size(), 512, "the reported size must be ADOPTED, not merely read");
        assert_eq!(dap.words_per_packet(), 126, "and spent: 126 words a packet, against 14");
    }

    /// A probe that will not say keeps the floor, and a probe that overstates is clamped to the
    /// reply buffer -- because a reply longer than the buffer is a TRUNCATED reply, and truncation
    /// here would corrupt a bulk read rather than fail it.
    #[test]
    fn an_unreported_or_oversized_packet_size_falls_back_to_something_the_buffer_can_hold() {
        let connect = |last: Vec<u8>| {
            vec![
                echo(proto::cmd::CONNECT, &[Port::Swd as u8]),
                echo(proto::cmd::SWJ_CLOCK, &[0x00]),
                echo(proto::cmd::SWD_CONFIGURE, &[0x00]),
                echo(proto::cmd::TRANSFER_CONFIGURE, &[0x00]),
                last,
                echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
                echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
                echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
                echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            ]
        };

        let mut silent = Dap::new(Mock::new(connect(vec![proto::cmd::INFO, 0x00])));
        silent.connect_swd().unwrap();
        assert_eq!(silent.packet_size(), PACKET, "no answer means the floor, not a guess");
        assert_eq!(silent.words_per_packet(), 14, "which is the width this crate always used");

        let mut huge = Dap::new(Mock::new(connect(vec![proto::cmd::INFO, 0x02, 0x00, 0x80])));
        huge.connect_swd().unwrap();
        assert_eq!(huge.packet_size(), MAX_PACKET, "clamped to what the buffer can actually hold");
    }

    #[test]
    fn dormant_connect_emits_the_selection_alert_then_reads_idcode() {
        let replies = vec![
            echo(proto::cmd::CONNECT, &[Port::Swd as u8]),
            echo(proto::cmd::SWJ_CLOCK, &[0x00]),
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            echo(proto::cmd::SWJ_SEQUENCE, &[0x00]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x77, 0x14, 0xb1, 0x0b],
        ];
        let mut dap = Dap::new(Mock::new(replies));
        dap.connect_swd_from_dormant().unwrap();
        assert_eq!(dap.read_idcode().unwrap(), 0x0bb1_1477);
        let alert = &dap.transport.sent[3];
        assert_eq!(alert[0], proto::cmd::SWJ_SEQUENCE);
        assert_eq!(alert[1], 128, "bit count");
        assert_eq!(&alert[2..18], &DORMANT_TO_SWD_ALERT, "the Arm dormant-to-SWD alert value");
        let activation = &dap.transport.sent[4];
        assert_eq!(activation[1], 12, "bit count");
        assert_eq!(&activation[2..4], &[0xa0, 0x01], "4 low + activation 0x1A");
    }

    /// **THE WAKE THROUGH THE TRAIT IS THE WIRE SEQUENCES ALONE**: no `DAP_Connect`, which can drive
    /// nRESET and release a target held in reset for an attach, and no `DAP_SWJ_Clock`.
    #[test]
    fn the_wake_through_the_trait_sends_the_wire_sequences_alone() {
        let replies = vec![echo(proto::cmd::SWJ_SEQUENCE, &[0x00]); 5];
        let mut dap = Dap::new(Mock::new(replies));
        assert!(lamella_probe_core::DapAccess::wake_from_dormant(&mut dap).unwrap());
        let sent = &dap.transport.sent;
        assert_eq!(sent.len(), 5, "{sent:?}");
        assert!(sent.iter().all(|packet| packet[0] == proto::cmd::SWJ_SEQUENCE), "{sent:?}");
        assert_eq!((sent[1][1], &sent[1][2..18]), (128, &DORMANT_TO_SWD_ALERT[..]), "the alert");
        assert_eq!((sent[2][1], &sent[2][2..4]), (12, &[0xa0, 0x01][..]), "the activation code");
    }

    /// **BACK TO DORMANT IS A LINE RESET, THEN THE SWD-TO-DORMANT SELECT `0xE3BC`, WITH NOTHING BETWEEN
    /// THEM**, and a probe that refuses either is an error, never a port left awake in silence.
    #[test]
    fn back_to_dormant_is_a_line_reset_then_the_select_with_nothing_between() {
        let mut dap = Dap::new(Mock::new(vec![echo(proto::cmd::SWJ_SEQUENCE, &[0x00]); 2]));
        dap.swd_to_dormant().unwrap();
        assert_eq!(dap.transport.sent, [proto::swj_sequence(51, &[0xff; 7]), proto::swj_sequence(16, &[0xbc, 0xe3])]);

        let mut refused = Dap::new(Mock::new(vec![echo(proto::cmd::SWJ_SEQUENCE, &[proto::DAP_ERROR])]));
        assert!(refused.swd_to_dormant().is_err());
    }

    /// **CONFIGURING THE MEM-AP IS ONE `CSW` WRITE AND NOTHING ELSE:** no `SELECT`, no power request and
    /// no `ABORT`, because its caller makes each of those as it chooses.
    #[test]
    fn configuring_the_mem_ap_is_one_csw_write_and_nothing_else() {
        let mut dap = Dap::new(Mock::new(vec![vec![proto::cmd::TRANSFER, 0x01, 0x01]]));
        dap.configure_mem_ap().unwrap();
        assert_eq!(dap.transport.sent, [proto::transfer_one(proto::ap_write(0x0), Some(CSW_WORD))]);
    }

    #[test]
    fn a_stale_reply_is_discarded_and_the_command_still_answers() {
        let replies = vec![
            echo(proto::cmd::SWJ_CLOCK, &[0x00]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x77, 0x14, 0xb1, 0x0b],
        ];
        let mut dap = Dap::new(Mock::new(replies));
        assert_eq!(dap.read_idcode().unwrap(), 0x0bb1_1477);
    }

    #[test]
    fn a_stale_refusal_is_still_only_backlog_when_the_real_echo_is_behind_it() {
        let replies = vec![
            vec![proto::INVALID_COMMAND, 0, 0],
            vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x77, 0x14, 0xb1, 0x0b],
        ];
        let mut dap = Dap::new(Mock::new(replies));
        assert_eq!(dap.read_idcode().unwrap(), 0x0bb1_1477);
    }

    #[test]
    fn a_probe_that_never_echoes_the_command_is_still_an_error() {
        let replies = vec![vec![proto::cmd::TRANSFER_BLOCK, 0, 0]; STALE_REPLY_LIMIT + 1];
        let mut dap = Dap::new(Mock::new(replies));
        assert!(matches!(dap.read_idcode(), Err(DapError::Unexpected { .. })));
    }

    #[test]
    fn an_empty_reply_is_never_taken_for_the_commands_echo() {
        let mut dap = Dap::new(Mock::new(vec![vec![]]));
        let err = dap.info_bytes(0xff).unwrap_err();
        assert!(
            matches!(err, DapError::Transport(_)),
            "expected the missing reply to surface as an error, got: {err}"
        );
    }

    /// What a scripted probe does at a read: give up, as a read the probe has not answered within
    /// the transport's timeout does, or deliver the next reply the probe sent.
    enum Read {
        GivesUp,
        Delivers(Vec<u8>),
    }

    /// A transport whose reads follow a script, counting the packets written to it.
    struct Scripted {
        reads: std::collections::VecDeque<Read>,
        written: usize,
    }

    impl Scripted {
        fn new(reads: Vec<Read>) -> Scripted {
            Scripted { reads: reads.into(), written: 0 }
        }
    }

    impl Transport for Scripted {
        fn write_packet(&mut self, _data: &[u8]) -> Result<(), TransportError> {
            self.written += 1;
            Ok(())
        }
        fn read_packet(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            match self.reads.pop_front() {
                Some(Read::Delivers(reply)) => {
                    buf[..reply.len()].copy_from_slice(&reply);
                    Ok(reply.len())
                }
                Some(Read::GivesUp) | None => Err(TransportError("USB read timed out".into())),
            }
        }
    }

    /// The reply to a single-access read `DAP_Transfer`: one transfer done, acknowledged with
    /// `ack`, and the word read.
    fn transfer_reply(ack: u8, word: u32) -> Vec<u8> {
        let mut reply = vec![proto::cmd::TRANSFER, 0x01, ack];
        reply.extend_from_slice(&word.to_le_bytes());
        reply
    }

    #[test]
    fn a_reply_that_arrives_after_its_read_gave_up_is_never_read_as_the_next_answer() {
        let mut dap = Dap::new(Scripted::new(vec![
            Read::GivesUp,
            Read::Delivers(transfer_reply(0x01, 0x2ba0_1477)),
        ]));
        let first = dap.read_dp(0x0);
        assert!(matches!(first, Err(DapError::Transport(_))), "the read that gave up fails: {first:?}");
        let second = dap.read_dp(0x4);
        assert!(
            matches!(second, Err(DapError::Transport(_))),
            "after a read gave up, every later call fails; got {second:?}"
        );
        assert_eq!(dap.transport().written, 1, "nothing is written to the probe after the read that gave up");
        assert_eq!(dap.transport().reads.len(), 1, "the late reply is left in the pipe, unread");
        assert_eq!(
            second.unwrap_err().to_string(),
            first.unwrap_err().to_string(),
            "a later call fails for the reason the link failed"
        );
        assert_eq!(
            dap.stopped_answering(),
            Some(lamella_probe_core::probe_stopped_answering("USB read timed out"))
        );
    }

    #[test]
    fn a_fault_or_a_wait_the_probe_answered_leaves_the_session_working() {
        let mut dap = Dap::new(Scripted::new(vec![
            Read::Delivers(transfer_reply(0x04, 0)),
            Read::Delivers(transfer_reply(0x02, 0)),
            Read::Delivers(transfer_reply(0x01, 0x2ba0_1477)),
        ]));
        assert!(matches!(dap.read_dp(0x0), Err(DapError::Ack(Ack::Fault))));
        assert!(matches!(dap.read_dp(0x0), Err(DapError::Ack(Ack::Wait))));
        assert_eq!(dap.read_dp(0x0).unwrap(), 0x2ba0_1477);
        assert_eq!(dap.transport().written, 3);
        assert_eq!(dap.stopped_answering(), None);
    }

    #[test]
    fn a_probe_whose_replies_never_echo_the_command_is_given_up_on() {
        let mut reads: Vec<Read> =
            (0..=STALE_REPLY_LIMIT).map(|_| Read::Delivers(vec![proto::cmd::INFO, 0x00])).collect();
        reads.push(Read::Delivers(transfer_reply(0x01, 7)));
        let mut dap = Dap::new(Scripted::new(reads));
        assert!(matches!(dap.read_dp(0x0), Err(DapError::Unexpected { .. })));
        let after = dap.read_dp(0x0);
        assert!(matches!(after, Err(DapError::Transport(_))), "got {after:?}");
        assert_eq!(dap.transport().written, 1, "nothing is written after the pairing was lost");
    }

    #[test]
    fn a_status_byte_the_reply_did_not_carry_is_not_read_from_the_last_reply() {
        let mut dap = Dap::new(Mock::new(vec![
            echo(proto::cmd::SWJ_CLOCK, &[proto::DAP_OK]),
            vec![proto::cmd::SWJ_CLOCK],
        ]));
        dap.set_clock(1_000_000).unwrap();
        let err = dap.set_clock(1_000_000).unwrap_err();
        assert!(
            matches!(err, DapError::Status { command, .. } if command == proto::cmd::SWJ_CLOCK),
            "expected the missing status to be reported against DAP_SWJ_Clock, got: {err}"
        );
    }

    #[test]
    fn a_zero_length_packet_ahead_of_the_reply_is_skipped_like_backlog() {
        let mut dap = Dap::new(Mock::new(vec![vec![], echo(proto::cmd::SWJ_CLOCK, &[proto::DAP_OK])]));
        dap.set_clock(1_000_000).unwrap();
    }

    #[test]
    fn a_probe_that_only_ever_sends_empty_packets_is_reported_as_truncated() {
        let mut dap = Dap::new(Mock::new(vec![vec![]; STALE_REPLY_LIMIT + 1]));
        let err = dap.set_clock(1_000_000).unwrap_err();
        assert!(
            matches!(err, DapError::Proto(proto::ProtoError::Truncated)),
            "expected a truncated reply, got: {err}"
        );
    }

    #[test]
    fn an_unimplemented_command_is_named_rather_than_timing_out() {
        let mut dap = Dap::new(Mock::new(vec![
            echo(proto::cmd::SWJ_SEQUENCE, &[proto::DAP_OK]),
            echo(proto::cmd::SWJ_SEQUENCE, &[proto::DAP_OK]),
            vec![proto::INVALID_COMMAND, 0x00],
        ]));
        let err = dap.select_multidrop_target(0x0100_2927).unwrap_err();
        assert!(
            matches!(err, DapError::Unsupported { command } if command == proto::cmd::SWD_SEQUENCE),
            "expected an Unsupported naming DAP_SWD_Sequence, got: {err}"
        );
    }

    /// The clock goes out as `DAP_SWJ_Clock` with the rate in hertz, little-endian, and a probe's
    /// refusal of it fails the call.
    #[test]
    fn a_clock_is_asked_for_in_hertz_and_a_refusal_is_reported() {
        let mut dap = Dap::new(Mock::new(vec![
            echo(proto::cmd::SWJ_CLOCK, &[proto::DAP_OK]),
            echo(proto::cmd::SWJ_CLOCK, &[proto::DAP_ERROR]),
        ]));
        dap.set_clock(10_000_000).unwrap();
        assert_eq!(dap.transport().sent, vec![vec![0x11, 0x80, 0x96, 0x98, 0x00]]);
        let err = dap.set_clock(100_000_000).unwrap_err();
        assert!(
            matches!(err, DapError::Status { command, status }
                if command == proto::cmd::SWJ_CLOCK && status == proto::DAP_ERROR),
            "expected a Status naming DAP_SWJ_Clock, got: {err}"
        );
    }

    #[test]
    fn a_dap_error_status_fails_the_command_that_earned_it() {
        let replies = vec![
            echo(proto::cmd::CONNECT, &[Port::Swd as u8]),
            echo(proto::cmd::SWJ_CLOCK, &[proto::DAP_ERROR]),
        ];
        let mut dap = Dap::new(Mock::new(replies));
        let err = dap.connect_swd().unwrap_err();
        assert!(
            matches!(err, DapError::Status { command, status }
                if command == proto::cmd::SWJ_CLOCK && status == proto::DAP_ERROR),
            "expected a Status naming DAP_SWJ_Clock, got: {err}"
        );
    }

    #[test]
    fn the_status_check_does_not_fire_on_a_reply_whose_second_byte_is_not_a_status() {
        let mut dap = Dap::new(Mock::new(vec![
            echo(proto::cmd::INFO, &[0x04, b'v', b'1', b'.', b'0']),
            echo(proto::cmd::SWJ_PINS, &[proto::PIN_SWDIO]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x77, 0x14, 0xb1, 0x0b],
            echo(proto::cmd::CONNECT, &[Port::Swd as u8]),
        ]));
        assert_eq!(dap.info_string(0x01).unwrap(), "v1.0");
        assert_eq!(dap.read_swd_pins().unwrap(), proto::PIN_SWDIO);
        assert_eq!(dap.read_idcode().unwrap(), 0x0bb1_1477);
        dap.connect_port(Port::Swd).unwrap();
    }

    #[test]
    fn reading_the_swd_pins_returns_the_levels_and_not_the_echoed_command_id() {
        let mut dap = Dap::new(Mock::new(vec![echo(
            proto::cmd::SWJ_PINS,
            &[proto::PIN_SWDIO | proto::PIN_NRESET],
        )]));
        let pins = dap.read_swd_pins().unwrap();
        assert_eq!(pins, proto::PIN_SWDIO | proto::PIN_NRESET);
        assert_ne!(pins, proto::cmd::SWJ_PINS, "the echoed command id, not the pin levels");
    }

    #[test]
    fn a_probe_that_could_not_select_swd_says_so_at_the_connect() {
        let mut dap = Dap::new(Mock::new(vec![echo(
            proto::cmd::CONNECT,
            &[proto::CONNECT_FAILED],
        )]));
        assert!(matches!(dap.connect_swd(), Err(DapError::Device(_))));
    }

    #[test]
    fn fault_ack_surfaces() {
        let mut dap = Dap::new(Mock::new(vec![vec![proto::cmd::TRANSFER, 0x00, 0x04]]));
        assert!(matches!(dap.read_idcode(), Err(DapError::Ack(Ack::Fault))));
    }

    #[test]
    fn read_word_returns_drw() {
        let replies = vec![
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, 0xef, 0xbe, 0xad, 0xde],
        ];
        let mut dap = Dap::new(Mock::new(replies));
        assert_eq!(dap.read_word(0x2000_0000).unwrap(), 0xdead_beef);
    }

    #[test]
    fn write_word_sends_tar_then_drw() {
        let replies = vec![
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
        ];
        let mut dap = Dap::new(Mock::new(replies));
        dap.write_word(0x2000_0000, 0xdead_beef).unwrap();
        assert_eq!(dap.transport.sent.len(), 2);
        assert_eq!(&dap.transport.sent[1][4..8], &[0xef, 0xbe, 0xad, 0xde]);
    }

    /// **`init_mem` READS `CTRL/STAT` BEFORE ITS POWER REQUEST,** so a release can give back what the
    /// session raised and nothing it found: `ABORT`, `SELECT`, the read, the request, its acknowledge,
    /// then `CSW`.
    #[test]
    fn init_mem_reads_ctrl_stat_then_powers_up_then_sets_csw() {
        let replies = vec![
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x40, 0x00, 0x00, 0x00],
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x40, 0x00, 0x00, 0xf0],
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
        ];
        let mut dap = Dap::new(Mock::new(replies));
        dap.init_mem().unwrap();
        let requests: Vec<u8> = dap.transport.sent.iter().map(|packet| packet[3]).collect();
        assert_eq!(
            requests,
            [
                proto::dp_write(0x0),
                proto::dp_write(0x8),
                proto::dp_read(0x4),
                proto::dp_write(0x4),
                proto::dp_read(0x4),
                proto::ap_write(0x0)
            ]
        );
    }

    #[test]
    fn halt_writes_dhcsr_with_key() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut dap = Dap::new(Mock::new(vec![ack.clone(), ack]));
        dap.halt().unwrap();
        assert_eq!(&dap.transport.sent[1][4..8], &0xa05f_0003u32.to_le_bytes());
    }

    #[test]
    fn call_target_sets_the_frame_and_returns_r0() {
        fn ack(r: &mut Vec<Vec<u8>>) {
            r.push(vec![proto::cmd::TRANSFER, 0x01, 0x01]);
        }
        fn read(r: &mut Vec<Vec<u8>>, v: u32) {
            let mut p = vec![proto::cmd::TRANSFER, 0x01, 0x01];
            p.extend_from_slice(&v.to_le_bytes());
            r.push(p);
        }
        fn write_word(r: &mut Vec<Vec<u8>>) {
            ack(r);
            ack(r);
        }
        fn read_word(r: &mut Vec<Vec<u8>>, v: u32) {
            ack(r);
            read(r, v);
        }
        fn write_core_reg(r: &mut Vec<Vec<u8>>) {
            write_word(r);
            write_word(r);
            read_word(r, 0x0001_0000);
        }

        let mut replies: Vec<Vec<u8>> = Vec::new();
        write_word(&mut replies);
        write_word(&mut replies);
        for _ in 0..8 {
            write_core_reg(&mut replies);
        }
        write_word(&mut replies);
        read_word(&mut replies, 0x0002_0000);
        write_word(&mut replies);
        read_word(&mut replies, 0x0001_0000);
        read_word(&mut replies, 42);

        let frame = CallFrame {
            sp: 0x2004_0000,
            trap: 0x2000_0000,
            poll_tries: 4,
        };
        let mut dap = Dap::new(Mock::new(replies));
        assert_eq!(dap.call_target(0x0000_1000, &[7], &frame).unwrap(), 42);

        let sent = &dap.transport().sent;
        let wrote = |v: u32| sent.iter().any(|p| p.len() >= 8 && p[4..8] == v.to_le_bytes());
        assert!(wrote(0xbe00_be00), "planted BKPT;BKPT at the return trap");
        assert!(wrote(0x0000_1000), "PC = the function address");
        assert!(wrote(0x2000_0001), "LR = trap | Thumb bit");
        assert!(wrote(0x2004_0000), "SP = the scratch stack");
        assert!(wrote(0x0100_0000), "xPSR = Thumb state");
        assert!(wrote(7), "r0 = the first argument");
    }

    #[test]
    fn step_masks_interrupts_in_a_separate_write_then_unmasks() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let halted = vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x00, 0x00, 0x02, 0x00];
        let replies = vec![
            ack.clone(),
            ack.clone(),
            ack.clone(),
            ack.clone(),
            ack.clone(),
            ack.clone(),
            ack.clone(),
            halted,
            ack.clone(),
            ack.clone(),
            ack.clone(),
            ack.clone(),
        ];
        let mut dap = Dap::new(Mock::new(replies));
        dap.step().unwrap();
        assert_eq!(&dap.transport.sent[3][4..8], &0xa05f_000bu32.to_le_bytes());
        assert_eq!(&dap.transport.sent[5][4..8], &0xa05f_000du32.to_le_bytes());
        assert_eq!(&dap.transport.sent[9][4..8], &0xa05f_0003u32.to_le_bytes());
    }

    #[test]
    fn read_core_reg_selects_then_reads_dcrdr() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let regrdy = vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00];
        let value = vec![proto::cmd::TRANSFER, 0x01, 0x01, 0xef, 0xbe, 0xad, 0xde];
        let replies = vec![
            ack.clone(),
            ack.clone(),
            ack.clone(),
            regrdy,
            ack.clone(),
            value,
        ];
        let mut dap = Dap::new(Mock::new(replies));
        assert_eq!(dap.read_core_reg(15).unwrap(), 0xdead_beef);
    }

    #[test]
    fn write_core_reg_writes_dcrdr_then_dcrsr() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let regrdy = vec![proto::cmd::TRANSFER, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00];
        let replies = vec![
            ack.clone(),
            ack.clone(),
            ack.clone(),
            ack.clone(),
            ack.clone(),
            regrdy,
        ];
        let mut dap = Dap::new(Mock::new(replies));
        dap.write_core_reg(0, 0xcafe_f00d).unwrap();
        assert_eq!(&dap.transport.sent[1][4..8], &0xcafe_f00du32.to_le_bytes());
        assert_eq!(&dap.transport.sent[3][4..8], &0x0001_0000u32.to_le_bytes());
    }

    #[test]
    fn reset_and_run_resets_then_resumes() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut dap = Dap::new(Mock::new(vec![ack.clone(), ack.clone(), ack.clone(), ack]));
        dap.reset_and_run().unwrap();
        assert_eq!(&dap.transport.sent[1][4..8], &0x05fa_0004u32.to_le_bytes());
        assert_eq!(
            &dap.transport.sent[3][4..8],
            &(DBGKEY | C_DEBUGEN).to_le_bytes()
        );
    }

    /// A `DAP_Transfer` read reply carrying `value` -- how the mock answers a `read_word`.
    fn read_reply(value: u32) -> Vec<u8> {
        let mut reply = vec![proto::cmd::TRANSFER, 0x01, 0x01];
        reply.extend_from_slice(&value.to_le_bytes());
        reply
    }

    /// An `FP_CTRL` value reporting revision `rev` in bits [31:28] and `num_code` comparators in
    /// its split [14:12]:[7:4] field -- the two facts one read of this register carries.
    fn fp_ctrl(rev: u32, num_code: u32) -> Vec<u8> {
        read_reply((rev << 28) | (((num_code >> 4) & 0x7) << 12) | ((num_code & 0xf) << 4))
    }

    /// Every breakpoint write costs a preceding `FP_CTRL` READ, because the comparator layout is a
    /// property of the part rather than of the architecture. That read is a `TAR` write plus a
    /// `DRW` read, so it occupies the first two packets and the programming begins at the third.
    #[test]
    fn set_breakpoint_reads_the_revision_then_enables_fpb_and_sets_comp() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let replies =
            vec![ack.clone(), fp_ctrl(0, 4), ack.clone(), ack.clone(), ack.clone(), ack];
        let mut dap = Dap::new(Mock::new(replies));
        dap.set_breakpoint(0x0000_0030).unwrap();
        assert_eq!(&dap.transport.sent[3][4..8], &0b11u32.to_le_bytes());
        let expected = (0b01u32 << 30) | (0x30 & 0x1fff_fffc) | 1;
        assert_eq!(&dap.transport.sent[5][4..8], &expected.to_le_bytes());
    }

    /// ASKING FOR MORE BREAKPOINTS THAN THE PART HAS COMPARATORS IS A REFUSAL, NOT A QUIET
    /// TRUNCATION. A caller asking for more comparators than the target has must be told so: arming
    /// the first few and dropping the rest silently looks, in a debug session, like a target that
    /// ignores breakpoints.
    #[test]
    fn more_breakpoints_than_comparators_is_refused_rather_than_truncated() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut dap = Dap::new(Mock::new(vec![ack, fp_ctrl(1, 4)]));
        let six = [0x100, 0x200, 0x300, 0x400, 0x500, 0x600];
        assert!(matches!(dap.set_breakpoints(&six), Err(DapError::Device(_))));
        assert_eq!(dap.transport.sent.len(), 2);
    }

    /// The capacity comes off the part, so a unit reporting more than four gets more than four --
    /// and the count is read from BOTH halves of the SPLIT field, because a 16-comparator part's low
    /// half is zero and reads back as zero on its own.
    #[test]
    fn a_unit_reporting_more_than_four_comparators_gets_all_of_them_programmed() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut replies = vec![ack.clone(), fp_ctrl(1, 16)];
        replies.extend(vec![ack; 2 + 32]);
        let mut dap = Dap::new(Mock::new(replies));
        dap.set_breakpoints(&[0x0800_1000, 0x0800_2000]).unwrap();
        assert_eq!(&dap.transport.sent[5][4..8], &0x0800_1001u32.to_le_bytes());
        assert_eq!(&dap.transport.sent[7][4..8], &0x0800_2001u32.to_le_bytes());
        assert_eq!(&dap.transport.sent[35][4..8], &0u32.to_le_bytes());
    }

    /// THE CASE THAT WOULD BE SILENTLY WRONG. On a part reporting revision 1 (FPB version 2) the
    /// comparator is `BPADDR` in bits [31:1] with no match field, so the V1 word -- which sets bit
    /// 30 or 31 and drops the address above bit 28 -- would arm a breakpoint at some other address
    /// entirely while every transfer acknowledged.
    #[test]
    fn a_revision_2_part_gets_the_bpaddr_layout_and_not_the_match_field() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let replies =
            vec![ack.clone(), fp_ctrl(1, 4), ack.clone(), ack.clone(), ack.clone(), ack];
        let mut dap = Dap::new(Mock::new(replies));
        dap.set_breakpoint(0x0800_1235).unwrap();
        assert_eq!(&dap.transport.sent[5][4..8], &0x0800_1235u32.to_le_bytes());
        let v1 = (0b10u32 << 30) | (0x0800_1235 & 0x1fff_fffc) | 1;
        assert_ne!(&dap.transport.sent[5][4..8], &v1.to_le_bytes());
    }

    /// A revision the architecture reserves is refused, not guessed. Planting a comparator in an
    /// unknown layout does not fail loudly -- it breaks somewhere else.
    #[test]
    fn a_reserved_revision_is_refused_rather_than_encoded() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut dap = Dap::new(Mock::new(vec![ack, fp_ctrl(0xd, 4)]));
        assert!(matches!(dap.set_breakpoint(0x0000_0030), Err(DapError::Device(_))));
    }

    /// AN EMPTY SET LEAVES THE UNIT OFF. Arming anything turns the FPB on, and an empty set clears
    /// every comparator and turns it off, whatever state it was found in: clearing the comparators
    /// alone would leave "remove my last breakpoint" with the part enabled -- inert, because a
    /// cleared comparator matches nothing, and still not off.
    #[test]
    fn an_empty_breakpoint_set_disables_the_unit_rather_than_only_clearing_it() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut replies = vec![ack.clone(), fp_ctrl(1, 4)];
        replies.extend(vec![ack; 10]);
        let mut dap = Dap::new(Mock::new(replies));
        dap.set_breakpoints(&[]).unwrap();
        assert_eq!(&dap.transport.sent[3][4..8], &FP_CTRL_KEY.to_le_bytes());
        assert_eq!(&dap.transport.sent[5][4..8], &0u32.to_le_bytes());
    }

    /// The counterpart, so the pair shows the enable bit tracks the SET and not the call: a
    /// non-empty set must still turn the unit on.
    #[test]
    fn a_non_empty_breakpoint_set_enables_the_unit() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut replies = vec![ack.clone(), fp_ctrl(1, 4)];
        replies.extend(vec![ack; 10]);
        let mut dap = Dap::new(Mock::new(replies));
        dap.set_breakpoints(&[0x0800_1000]).unwrap();
        assert_eq!(&dap.transport.sent[3][4..8], &(FP_CTRL_KEY | FP_CTRL_ENABLE).to_le_bytes());
    }

    #[test]
    fn set_breakpoints_programs_four_comparators() {
        let ack = echo(proto::cmd::TRANSFER, &[0x01, 0x01]);
        let mut replies = vec![ack.clone(), fp_ctrl(0, 4)];
        replies.extend(vec![ack; 10]);
        let mut dap = Dap::new(Mock::new(replies));
        dap.set_breakpoints(&[0x0000_0030, 0x0000_0050]).unwrap();
        let comp0 = (0b01u32 << 30) | (0x30 & 0x1fff_fffc) | 1;
        let comp1 = (0b01u32 << 30) | (0x50 & 0x1fff_fffc) | 1;
        assert_eq!(&dap.transport.sent[5][4..8], &comp0.to_le_bytes());
        assert_eq!(&dap.transport.sent[7][4..8], &comp1.to_le_bytes());
        assert_eq!(&dap.transport.sent[11][4..8], &0u32.to_le_bytes());
    }


    /// `CTRL/STAT.CDBGPWRUPREQ` and `CTRL/STAT.CSYSPWRUPREQ` (ADIv5.2, IHI 0031G, B2.2.3).
    const DEBUG_POWER: u32 = 1 << 28;
    const SYSTEM_POWER: u32 = 1 << 30;

    /// One debug port on a model bus: its identity, its `SELECT`, and `CTRL/STAT`'s writable bits.
    #[derive(Clone, Copy, Debug)]
    struct BusPort {
        target_id: u32,
        dpidr: u32,
        select: u32,
        ctrl_stat: u32,
    }

    impl BusPort {
        const fn new(target_id: u32, dpidr: u32) -> BusPort {
            BusPort { target_id, dpidr, select: 0, ctrl_stat: 0 }
        }

        const fn found(mut self, ctrl_stat: u32) -> BusPort {
            self.ctrl_stat = ctrl_stat;
            self
        }
    }

    /// A lone debug port, as most parts have.
    const ONE_PORT: BusPort = BusPort::new(0, 0x0bb1_1477);
    /// An RP2040's three ports on its one bus, at their documented addresses (RP2040 datasheet, 2.3.4).
    const CORE_0: BusPort = BusPort::new(0x0100_2927, 0x0bc1_2477);
    const CORE_1: BusPort = BusPort::new(0x1100_2927, 0x0bc1_2477);
    const RESCUE: BusPort = BusPort::new(0xf100_2927, 0x1021_2927);

    /// What a [`Bus`] holds.
    struct BusState {
        ports: Vec<BusPort>,
        /// The port the wire reaches: the first after a line reset, as a lone port answers and as an
        /// RP2040's core 0 does; after a `TARGETSEL`, the port it named, if any.
        reaching: Option<usize>,
        /// Every write to a port's register `0x4`: the port, the `DPBANKSEL` it landed in, and the word.
        register_4: Vec<(usize, u32, u32)>,
        targetsel: Vec<u32>,
        sent: Vec<Vec<u8>>,
        /// How many packets the probe takes before it stops answering.
        answers: usize,
        replies: std::collections::VecDeque<Vec<u8>>,
    }

    /// A model SWD bus behind a CMSIS-DAP probe, answering every command from each port's `SELECT` and
    /// `CTRL/STAT`. It is shared, so a test can look at it after the `Dap` that drove it is gone.
    #[derive(Clone)]
    struct Bus(std::rc::Rc<std::cell::RefCell<BusState>>);

    impl Bus {
        fn new(ports: &[BusPort]) -> Bus {
            Bus(std::rc::Rc::new(std::cell::RefCell::new(BusState {
                ports: ports.to_vec(),
                reaching: Some(0),
                register_4: Vec::new(),
                targetsel: Vec::new(),
                sent: Vec::new(),
                answers: usize::MAX,
                replies: std::collections::VecDeque::new(),
            })))
        }

        /// The words written to port `at`'s `CTRL/STAT`, which is its register `0x4` in bank 0.
        fn ctrl_stat_writes(&self, at: usize) -> Vec<u32> {
            let state = self.0.borrow();
            state.register_4.iter().filter(|write| (write.0, write.1) == (at, 0)).map(|write| write.2).collect()
        }

        /// The power requests port `at` holds now.
        fn requests(&self, at: usize) -> u32 {
            self.0.borrow().ports[at].ctrl_stat & (DEBUG_POWER | SYSTEM_POWER)
        }

        fn sent(&self) -> Vec<Vec<u8>> {
            self.0.borrow().sent.clone()
        }
    }

    impl BusState {
        fn transfer(&mut self, request: u8, value: Option<u32>) -> Vec<u8> {
            const OK: u8 = 0b001;
            const NO_ACK: u8 = 0b111;
            let word = |word: u32| {
                let mut reply = vec![proto::cmd::TRANSFER, 1, OK];
                reply.extend_from_slice(&word.to_le_bytes());
                reply
            };
            let Some(at) = self.reaching else {
                return vec![proto::cmd::TRANSFER, 0, NO_ACK];
            };
            let port = &mut self.ports[at];
            let register = request & 0x0c;
            let bank = port.select & 0xf;
            match (request & 1 != 0, value) {
                (false, None) => word(match (register, bank) {
                    (0x0, _) => port.dpidr,
                    (0x4, 0) => port.ctrl_stat | ((port.ctrl_stat & (DEBUG_POWER | SYSTEM_POWER)) << 1),
                    (0x4, 2) => port.target_id,
                    _ => 0,
                }),
                (false, Some(value)) => {
                    match register {
                        0x4 => {
                            self.register_4.push((at, bank, value));
                            if bank == 0 {
                                port.ctrl_stat = value & 0x57ff_ff0d;
                            }
                        }
                        0x8 => port.select = value,
                        _ => {}
                    }
                    vec![proto::cmd::TRANSFER, 1, OK]
                }
                (true, None) => word(0),
                (true, Some(_)) => vec![proto::cmd::TRANSFER, 1, OK],
            }
        }
    }

    impl Transport for Bus {
        fn write_packet(&mut self, data: &[u8]) -> Result<(), TransportError> {
            let mut state = self.0.borrow_mut();
            state.sent.push(data.to_vec());
            if state.sent.len() > state.answers {
                return Err(TransportError("the probe stopped answering".into()));
            }
            let reply = match data[0] {
                proto::cmd::INFO if data[1] == 0xff => vec![proto::cmd::INFO, 2, 0x40, 0x00],
                proto::cmd::INFO => vec![proto::cmd::INFO, 0],
                proto::cmd::CONNECT => vec![proto::cmd::CONNECT, data[1]],
                id @ (proto::cmd::DISCONNECT
                | proto::cmd::SWJ_CLOCK
                | proto::cmd::SWD_CONFIGURE
                | proto::cmd::TRANSFER_CONFIGURE) => vec![id, proto::DAP_OK],
                proto::cmd::SWJ_SEQUENCE => {
                    if data[1] >= 50 && data[2..].iter().all(|&byte| byte == 0xff) {
                        state.reaching = Some(0);
                    }
                    vec![proto::cmd::SWJ_SEQUENCE, proto::DAP_OK]
                }
                proto::cmd::SWD_SEQUENCE => {
                    let id = u32::from_le_bytes([data[6], data[7], data[8], data[9]]);
                    state.targetsel.push(id);
                    state.reaching = state.ports.iter().position(|port| port.target_id == id);
                    vec![proto::cmd::SWD_SEQUENCE, proto::DAP_OK, 0xff]
                }
                proto::cmd::TRANSFER => {
                    let request = data[3];
                    let value = (request & 0b10 == 0).then(|| u32::from_le_bytes([data[4], data[5], data[6], data[7]]));
                    state.transfer(request, value)
                }
                _ => vec![proto::INVALID_COMMAND],
            };
            state.replies.push_back(reply);
            Ok(())
        }

        fn read_packet(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            let reply = self.0.borrow_mut().replies.pop_front().ok_or_else(|| TransportError("nothing was asked".into()))?;
            buf[..reply.len()].copy_from_slice(&reply);
            Ok(reply.len())
        }
    }

    /// A session on `bus` with the wire up and the port's `DPIDR` read.
    fn opened(bus: &Bus) -> Dap<Bus> {
        let mut dap = Dap::new(bus.clone());
        dap.connect_swd().unwrap();
        dap.read_idcode().unwrap();
        dap
    }

    fn dp_read_packet(register: u8) -> Vec<u8> {
        proto::transfer_one(proto::dp_read(register), None)
    }

    fn dp_write_packet(register: u8, value: u32) -> Vec<u8> {
        proto::transfer_one(proto::dp_write(register), Some(value))
    }

    /// **A SESSION GIVES BACK THE POWER REQUESTS IT RAISED, WHETHER IT IS RELEASED OR DROPPED:** a port
    /// found with neither request is left with neither. Both ways of powering a port up are covered: this
    /// crate's own memory setup, and the shared ADIv5 bridge's, which is how a flash route powers a port
    /// up before it drops the probe. A release disconnects after the give-back; a drop does not.
    #[test]
    fn a_session_gives_back_the_power_requests_it_raised_whether_it_is_released_or_dropped() {
        use lamella_probe_core::{ArmDap, TargetAccess};
        /// A session on a bus, with its port powered up.
        type PoweredUp = fn(&Bus) -> Dap<Bus>;
        let ours: PoweredUp = |bus| {
            let mut dap = opened(bus);
            dap.init_mem().unwrap();
            dap
        };
        let bridge: PoweredUp = |bus| {
            let mut target = ArmDap::new(Dap::new(bus.clone()));
            TargetAccess::connect(&mut target).unwrap();
            TargetAccess::init_mem(&mut target).unwrap();
            target.into_inner()
        };
        for (shape, power_up) in [("Dap::init_mem", ours), ("ArmDap", bridge)] {
            for released in [true, false] {
                let bus = Bus::new(&[ONE_PORT]);
                let mut dap = power_up(&bus);
                if released {
                    dap.release().unwrap();
                }
                drop(dap);
                assert_eq!(bus.ctrl_stat_writes(0), [DEBUG_POWER | SYSTEM_POWER, 0], "{shape}, released {released}");
                assert_eq!(bus.requests(0), 0, "{shape}, released {released}");
                let disconnected = bus.sent().last() == Some(&proto::disconnect().to_vec());
                assert_eq!(disconnected, released, "{shape}, released {released}");
            }
        }
    }

    /// **A REQUEST THE PORT WAS FOUND WITH IS LEFT AS FOUND, AND ONLY WHAT THE SESSION RAISED IS
    /// LOWERED:** an earlier session can leave a request set, and the release puts back what was found,
    /// not a cleared word.
    #[test]
    fn a_request_the_port_was_found_with_is_left_as_found() {
        let bus = Bus::new(&[ONE_PORT.found(DEBUG_POWER | SYSTEM_POWER)]);
        let mut dap = opened(&bus);
        dap.init_mem().unwrap();
        dap.release().unwrap();
        assert_eq!(bus.ctrl_stat_writes(0), [DEBUG_POWER | SYSTEM_POWER], "nothing to give back");
        assert_eq!(bus.requests(0), DEBUG_POWER | SYSTEM_POWER);

        let bus = Bus::new(&[ONE_PORT.found(DEBUG_POWER)]);
        let mut dap = opened(&bus);
        dap.init_mem().unwrap();
        dap.release().unwrap();
        assert_eq!(bus.ctrl_stat_writes(0), [DEBUG_POWER | SYSTEM_POWER, DEBUG_POWER]);
        assert_eq!(bus.requests(0), DEBUG_POWER);
    }

    /// **THE GIVE-BACK REACHES `CTRL/STAT` WHATEVER BANK THE SESSION LEFT SELECTED:** register `0x4` is
    /// `CTRL/STAT` only while `SELECT.DPBANKSEL` is 0 (IHI 0031G, B2.2.9), so a session that ends in
    /// another bank has bank 0 put back first, and nothing lands in the other bank's register.
    #[test]
    fn the_give_back_reaches_ctrl_stat_whatever_bank_the_session_left_selected() {
        let bus = Bus::new(&[ONE_PORT]);
        let mut dap = opened(&bus);
        dap.init_mem().unwrap();
        DapAccess::write_dp(&mut dap, 0x8, 0x2).unwrap();
        DapAccess::read_dp(&mut dap, 0x4).unwrap();
        dap.release().unwrap();
        assert_eq!(bus.0.borrow().register_4, [(0, 0, DEBUG_POWER | SYSTEM_POWER), (0, 0, 0)]);
        assert_eq!(bus.0.borrow().ports[0].select & 0xf, 0);
        assert_eq!(bus.requests(0), 0);
    }

    /// **ON A MULTIDROP BUS THE REQUEST IS GIVEN BACK ON THE PORT THAT GOT IT,** reached as it was reached
    /// then: by its `TARGETSEL`, or, for a port a session reached with none, by a line reset alone. Every
    /// other port is left as it was found. Modeled on an RP2040, whose cores and rescue port share a bus.
    #[test]
    fn on_a_multidrop_bus_the_request_is_given_back_on_the_port_that_got_it() {
        let bus = Bus::new(&[CORE_0, CORE_1, RESCUE]);
        let mut dap = opened(&bus);
        assert_eq!(dap.select_multidrop_target(CORE_0.target_id).unwrap(), CORE_0.dpidr);
        dap.init_mem().unwrap();
        assert_eq!(dap.select_multidrop_target(CORE_1.target_id).unwrap(), CORE_1.dpidr);
        dap.release().unwrap();
        assert_eq!(bus.ctrl_stat_writes(0), [DEBUG_POWER | SYSTEM_POWER, 0]);
        assert!(bus.ctrl_stat_writes(1).is_empty() && bus.ctrl_stat_writes(2).is_empty());
        assert_eq!(bus.0.borrow().targetsel, [CORE_0.target_id, CORE_1.target_id, CORE_0.target_id]);
        assert_eq!(bus.requests(0), 0);

        let bus = Bus::new(&[CORE_0, CORE_1, RESCUE]);
        let mut dap = opened(&bus);
        dap.init_mem().unwrap();
        dap.select_multidrop_target(CORE_1.target_id).unwrap();
        dap.release().unwrap();
        assert_eq!(bus.ctrl_stat_writes(0), [DEBUG_POWER | SYSTEM_POWER, 0]);
        assert!(bus.ctrl_stat_writes(1).is_empty() && bus.ctrl_stat_writes(2).is_empty());
        assert_eq!(bus.0.borrow().targetsel, [CORE_1.target_id], "a line reset reaches the port again");
    }

    /// **ON A RESCUE PORT A RELEASE NEVER MAKES A HOLD, AND ENDS ONE THIS SESSION MADE.** A debug power
    /// request on an RP2040's rescue port holds the chip in reset for as long as it stays set (RP2040
    /// datasheet, 2.3.4.2 and 2.12.1). A release only ever lowers a request, so one the session found set
    /// and lowered stays lowered, and one it raised there is lowered too.
    #[test]
    fn on_a_rescue_port_a_release_never_makes_a_hold_and_ends_one_this_session_made() {
        let bus = Bus::new(&[CORE_0, CORE_1, RESCUE.found(DEBUG_POWER)]);
        let mut dap = opened(&bus);
        dap.select_multidrop_target(RESCUE.target_id).unwrap();
        DapAccess::write_dp(&mut dap, 0x8, 0).unwrap();
        assert_eq!(DapAccess::read_dp(&mut dap, 0x4).unwrap() & DEBUG_POWER, DEBUG_POWER, "found holding");
        DapAccess::write_dp(&mut dap, 0x4, 0).unwrap();
        dap.release().unwrap();
        assert_eq!(bus.ctrl_stat_writes(2), [0], "the release writes no request back");
        assert_eq!(bus.requests(2), 0);

        let bus = Bus::new(&[CORE_0, CORE_1, RESCUE]);
        let mut dap = opened(&bus);
        dap.select_multidrop_target(RESCUE.target_id).unwrap();
        DapAccess::write_dp(&mut dap, 0x8, 0).unwrap();
        DapAccess::write_dp(&mut dap, 0x4, DEBUG_POWER).unwrap();
        dap.release().unwrap();
        assert_eq!(bus.ctrl_stat_writes(2), [DEBUG_POWER, 0]);
        assert_eq!(bus.requests(2), 0);
        assert!(bus.ctrl_stat_writes(0).is_empty() && bus.ctrl_stat_writes(1).is_empty());
    }

    /// **A SESSION THAT READ `CTRL/STAT` BEFORE IT RAISED A REQUEST IS SENT NO SECOND READ, AND ONE THAT
    /// ONLY READ IT IS SENT NOTHING FOR IT AT ITS RELEASE:** what a port held is learned from the session's
    /// own first read where there is one.
    #[test]
    fn a_session_that_read_ctrl_stat_first_is_sent_no_extra_read() {
        let disconnect = proto::disconnect().to_vec();
        let bus = Bus::new(&[ONE_PORT]);
        let mut dap = opened(&bus);
        let before = bus.sent().len();
        DapAccess::write_dp(&mut dap, 0x8, 0).unwrap();
        DapAccess::read_dp(&mut dap, 0x4).unwrap();
        dap.release().unwrap();
        assert_eq!(bus.sent()[before..], [dp_write_packet(0x8, 0), dp_read_packet(0x4), disconnect.clone()]);

        let bus = Bus::new(&[ONE_PORT]);
        let mut dap = opened(&bus);
        let before = bus.sent().len();
        DapAccess::write_dp(&mut dap, 0x8, 0).unwrap();
        DapAccess::read_dp(&mut dap, 0x4).unwrap();
        DapAccess::write_dp(&mut dap, 0x4, DEBUG_POWER).unwrap();
        DapAccess::write_dp(&mut dap, 0x4, 0).unwrap();
        dap.release().unwrap();
        assert_eq!(
            bus.sent()[before..],
            [dp_write_packet(0x8, 0), dp_read_packet(0x4), dp_write_packet(0x4, DEBUG_POWER), dp_write_packet(0x4, 0), disconnect]
        );
    }

    /// **A PROBE THAT STOPS ANSWERING ENDS THE GIVE-BACK AT ONCE:** after a command the probe did not
    /// carry, no other give-back is sent, so a session whose probe has gone waits out one timeout for it
    /// rather than one a port, and the disconnect is still tried.
    #[test]
    fn a_probe_that_stops_answering_ends_the_give_back_at_once() {
        let bus = Bus::new(&[CORE_0, CORE_1, RESCUE]);
        let mut dap = opened(&bus);
        dap.select_multidrop_target(CORE_0.target_id).unwrap();
        dap.init_mem().unwrap();
        dap.select_multidrop_target(CORE_1.target_id).unwrap();
        dap.init_mem().unwrap();
        let answered = bus.sent().len();
        bus.0.borrow_mut().answers = answered;
        assert!(dap.release().is_err());
        assert_eq!(bus.sent()[answered..], [dp_write_packet(0x4, 0), proto::disconnect().to_vec()]);
    }
}
