//! The CYW43439 and CYW4343W Wi-Fi driver as an owning `smoltcp` network device. A [`Station`]
//! owns the radio -- the driver over its bus, as a [`Chip`] -- and the clock it runs on, and the
//! station is the device: the stack's own receive and transmit calls pump the driver, so a backend
//! that owns its device runs the radio inside its drive loop with nothing else to schedule.
//! [`Station::start_bring_up`] takes the chip from power-up to a raised radio one rung per pass of
//! whatever pumps the station, the stack's own calls among them, so nothing waits for the radio;
//! [`Station::bring_up`] and [`Station::join`] wait for the same here, and the station reports the
//! link. [`Station::power_off`] takes the chip's power away again, and the next bring-up starts it
//! from off.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

/// The network stored on the board, in two slots that each erase on their own: the record the
/// board's other writers share.
pub use lamella_stored_settings as record;

/// The station as the Wi-Fi seam a language runtime reaches.
pub mod controller;

use lamella_wifi_cyw4343x::control::SERVICE_POLL_US;
use lamella_wifi_cyw4343x::data::ETHERNET_MAX;
use lamella_wifi_cyw4343x::gspi::{Gspi, GspiWire};
use lamella_wifi_cyw4343x::scan::SSID_MAX;
use lamella_wifi_cyw4343x::{
    Advertised, Capabilities, Clock, Credential, Driver, JoinFailure, LinkState, Micros, Outcome,
    Refusal, ScanRecord, Security, Transport, Wake,
};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;

#[cfg(test)]
mod tests;

/// The most driver polls one receive or transmit call of the stack's makes, so a call never runs
/// the bus unbounded. A call that reaches it leaves the driver due, and the next call goes on.
pub const POLLS_PER_CALL: u32 = 16;

/// The radio's pump and data plane: what a [`Station`] asks of it on every call of the stack's.
pub trait Radio {
    /// One bounded step of the driver.
    fn poll<C: Clock>(&mut self, clock: &mut C) -> Wake;

    /// Whether the chip's interrupt is asserted now, read without a bus transfer; `false` when the
    /// bus cannot tell, in which case the station waits out every deadline.
    fn interrupt(&mut self) -> bool;

    /// The Ethernet frame the last poll handed back.
    fn frame(&self) -> &[u8];

    /// The slot for an Ethernet frame of `len` bytes, the frame staged; `None` while one cannot be.
    fn stage(&mut self, len: usize) -> Option<&mut [u8]>;

    /// Write the staged frame if it can be written now: `Ok(true)` written, `Ok(false)` held.
    fn flush(&mut self) -> Result<bool, Refusal>;

    /// Whether a staged frame waits to be written.
    fn sending(&self) -> bool;

    /// Whether the control path answers and the driver services the packet channel.
    fn ready(&self) -> bool;

    /// The link's state.
    fn link(&self) -> LinkState;

    /// The rest begun by the last refused secret, including its spread, in microseconds.
    /// This is a duration, not a countdown; `None` after another failure, a join or a disconnect.
    fn backoff(&self) -> Option<Micros>;
}

/// The radio's requests, each recorded at once and carried out by the polls that follow. `'b` is the
/// life of the images and the credentials the driver holds by reference.
pub trait Control<'b>: Radio {
    /// Seeds the driver's spread on refused-secret rests. Without a seed, there is no spread.
    fn seed(&mut self, seed: u32);

    /// Bring the bus up and identify the chip.
    fn attach(&mut self) -> bool;

    /// Write the firmware and settings images and start the firmware.
    fn upload(&mut self, firmware: &'b [u8], settings: &'b [u8]) -> bool;

    /// Open the control path with the regulatory blob; the firmware's version reply must contain
    /// `version`.
    fn open(&mut self, regulatory: &'b [u8], version: &'b [u8]) -> bool;

    /// Bring the radio up and read the chip's own address.
    fn up(&mut self) -> bool;

    /// Join the network named `ssid` and keep it joined.
    fn join(&mut self, ssid: &'b [u8], credential: Credential<'b>) -> bool;

    /// Drop the network.
    fn disconnect(&mut self) -> bool;

    /// List the networks in range, one record per outcome, then the scan's end.
    fn scan(&mut self) -> bool;

    /// Look for `ssid`, repeating a completed scan with the name in the probe requests if needed.
    /// The driver holds the name until the scan ends.
    fn scan_for(&mut self, ssid: &'b [u8]) -> bool;

    /// Ask the firmware which features it has, among them whether it runs WPA3's SAE exchange.
    fn capabilities(&mut self) -> bool;

    /// Take the chip's power away, whatever the driver is doing: the power line lowered, and the
    /// driver and its bus made anew in their power-up state, so that the next attach powers the chip
    /// again from off.
    fn power_off(&mut self);
}

/// A bus that can read the chip's interrupt without a transfer.
pub trait Interrupt {
    /// Whether the chip's interrupt is asserted now.
    fn asserted(&mut self) -> bool;
}

/// The gSPI bus reads the interrupt on its shared data line, which the chip drives high between
/// frames to ask for service.
impl<W: GspiWire> Interrupt for Gspi<W> {
    fn asserted(&mut self) -> bool {
        self.wire_mut().irq_asserted()
    }
}

/// A bus that can take its chip's power away.
pub trait PowerLine: Sized {
    /// This bus with the chip's power line low, made anew in its power-up state: the next attach
    /// powers the chip from off, as at the board's start.
    fn powered_off(self) -> Self;
}

/// The gSPI bus lowers the module's power-enable line through its wire, and is made anew above the
/// same wire, for the same part.
impl<W: GspiWire> PowerLine for Gspi<W> {
    fn powered_off(self) -> Self {
        let part = self.part();
        let mut wire = self.into_wire();
        wire.set_power(false);
        Gspi::for_part(wire, part)
    }
}

/// The driver over its bus: the radio a board builds.
pub struct Chip<'b, T> {
    driver: Driver<'b>,
    /// The bus, which a power-off takes out and makes anew; present at every other time.
    bus: Option<T>,
}

impl<'b, T> Chip<'b, T> {
    /// The driver, in its power-up state, over `bus`.
    pub const fn new(bus: T) -> Self {
        Chip { driver: Driver::new(), bus: Some(bus) }
    }

    /// The driver.
    pub fn driver(&self) -> &Driver<'b> {
        &self.driver
    }

    /// The bus: present at every time but inside a power-off.
    pub fn bus(&self) -> Option<&T> {
        self.bus.as_ref()
    }
}

impl<T: Transport + Interrupt> Radio for Chip<'_, T> {
    fn poll<C: Clock>(&mut self, clock: &mut C) -> Wake {
        match &mut self.bus {
            Some(bus) => self.driver.poll(bus, clock),
            None => Wake::Idle,
        }
    }

    fn interrupt(&mut self) -> bool {
        self.bus.as_mut().is_some_and(|bus| bus.asserted())
    }

    fn frame(&self) -> &[u8] {
        self.driver.frame_payload()
    }

    fn stage(&mut self, len: usize) -> Option<&mut [u8]> {
        self.driver.stage(len)
    }

    fn flush(&mut self) -> Result<bool, Refusal> {
        match &mut self.bus {
            Some(bus) => self.driver.flush(bus),
            None => Ok(false),
        }
    }

    fn sending(&self) -> bool {
        self.driver.sending()
    }

    fn ready(&self) -> bool {
        self.driver.is_ready()
    }

    fn link(&self) -> LinkState {
        self.driver.link()
    }

    fn backoff(&self) -> Option<Micros> {
        self.driver.backoff()
    }
}

impl<'b, T: Transport + Interrupt + PowerLine> Control<'b> for Chip<'b, T> {
    fn seed(&mut self, seed: u32) {
        self.driver.seed(seed);
    }

    fn attach(&mut self) -> bool {
        self.driver.attach()
    }

    fn upload(&mut self, firmware: &'b [u8], settings: &'b [u8]) -> bool {
        self.driver.upload(firmware, settings)
    }

    fn open(&mut self, regulatory: &'b [u8], version: &'b [u8]) -> bool {
        self.driver.open(regulatory, Some(version))
    }

    fn up(&mut self) -> bool {
        self.driver.up()
    }

    fn join(&mut self, ssid: &'b [u8], credential: Credential<'b>) -> bool {
        self.driver.join_with(ssid, credential)
    }

    fn disconnect(&mut self) -> bool {
        self.driver.disconnect()
    }

    fn scan(&mut self) -> bool {
        self.driver.scan()
    }

    fn scan_for(&mut self, ssid: &'b [u8]) -> bool {
        self.driver.scan_for(ssid)
    }

    fn capabilities(&mut self) -> bool {
        self.driver.capabilities()
    }

    fn power_off(&mut self) {
        self.driver = Driver::new();
        if let Some(bus) = self.bus.take() {
            self.bus = Some(bus.powered_off());
        }
    }
}

/// The images the chip runs, and the version string the firmware's reply must contain. The station
/// holds them by reference for as long as the driver runs.
#[derive(Clone, Copy, Debug)]
pub struct Images<'b> {
    /// The firmware image.
    pub firmware: &'b [u8],
    /// The board-settings image in its converted form: NUL-separated `key=value` strings and a
    /// closing NUL.
    pub settings: &'b [u8],
    /// The regulatory blob.
    pub regulatory: &'b [u8],
    /// The version string the firmware's reply must contain.
    pub version: &'b [u8],
}

/// Why a bring-up or a join stopped short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The driver did not accept the named request in the state it was in.
    Rejected(&'static str),
    /// The driver stopped at a named stage.
    Refused(Refusal),
    /// The driver released the network because its advertised security cannot use the credential.
    /// Refused secrets remain with the driver for retry and do not produce this stop.
    JoinFailed(JoinFailure),
    /// The time allowed ran out first. A join goes on in the driver, and the link comes up later if
    /// the network is found while the station is pumped.
    TimedOut,
}

/// A step of the radio's bring-up: the request the station makes, which the step's outcome ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rung {
    /// Bring the bus up and identify the chip; ends at [`Outcome::Attached`].
    Attach,
    /// Write the images and start the firmware; ends at [`Outcome::Uploaded`].
    Upload,
    /// Open the control path, the firmware's version checked; ends at [`Outcome::Ready`].
    Open,
    /// Bring the radio up and read the chip's own address; ends at [`Outcome::Up`].
    Up,
}

/// Where the radio's bring-up is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BringUp {
    /// Not started: the chip is not running.
    Off,
    /// Under way at `rung`; `asked` once the driver has taken the rung's request.
    Starting {
        /// The rung under way.
        rung: Rung,
        /// Whether the driver has taken its request.
        asked: bool,
    },
    /// The radio is up, and [`Station::address`] holds the chip's own address.
    Up,
    /// It stopped short, and the radio does not run.
    Stopped(Stop),
}

/// What a bring-up shows as it goes: each outcome the driver hands back on the way, or the stop that
/// ended it short, with the microseconds since it began.
pub type Narration = fn(Result<Outcome, Stop>, Micros);

/// What the station has counted since it was built.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Frames the chip delivered and the station handed to the stack.
    pub received: u32,
    /// Frames the chip delivered while an earlier one still waited for the stack, and so dropped.
    pub dropped: u32,
    /// Frames the stack sent.
    pub sent: u32,
    /// Times the link was lost.
    pub link_losses: u32,
}

/// What one scan saw of the network it was asked to look for: the strongest of its access points,
/// and what any of them advertised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sighting {
    /// The record of the access point heard most strongly.
    pub strongest: ScanRecord,
    /// Whether any access point of the network may take a WPA2 join.
    pub wpa2: bool,
    /// Whether any access point of the network may take a WPA3 join.
    pub wpa3: bool,
    /// Whether any access point of the network is open.
    pub open: bool,
    /// Whether any access point of the network names SAE among its suites. A network whose records
    /// carry no readable suites may take either secured join; this says one was named.
    pub sae: bool,
    /// What the strongest access point advertised.
    pub advertised: Advertised,
}

/// What the station has seen of the driver's requests, kept so that a caller can follow a join, a
/// scan or a disconnect it started without pumping the driver itself: the stack's own calls pump
/// it, and each outcome passing through is recorded here. Every count only grows, so a caller tells
/// a new outcome from an old one by the count it read before.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Journal {
    /// The last failed join attempt.
    pub failure: Option<JoinFailure>,
    /// The link's state just after that failure: [`LinkState::Detached`] when the driver let the
    /// network go, so it will not try again.
    pub failure_link: Option<LinkState>,
    /// Failed join attempts.
    pub failures: u32,
    /// The access point of the last join that completed.
    pub joined: Option<[u8; 6]>,
    /// Joins completed, the driver's own re-joins after a lost link among them.
    pub joins: u32,
    /// Disconnects completed.
    pub disconnects: u32,
    /// Scans ended.
    pub scans: u32,
    /// What the last scan saw of the network it looked for; `None` when it saw none of it.
    pub sighting: Option<Sighting>,
    /// The firmware's answer to the capability query, once it has given one.
    pub capabilities: Option<Capabilities>,
}

/// The radio and its clock as one `smoltcp` device: the driver pumped inside the stack's receive
/// and transmit calls, each received frame copied out of the driver and handed to the stack with a
/// token for its reply, the stack's frames staged in the driver and written under the chip's credit
/// window.
///
/// The driver is polled only when it is due: at the instant its last wake named, at once while a
/// staged frame waits to be written, and -- when its wake allows it -- as soon as the chip's
/// interrupt is asserted. The driver checks every deadline against its own records, so a poll that
/// comes early costs bus time and nothing else.
pub struct Station<R, C> {
    radio: R,
    clock: C,
    next_poll: Micros,
    on_interrupt: bool,
    rx: [u8; ETHERNET_MAX],
    rx_len: usize,
    address: Option<[u8; 6]>,
    refusal: Option<Refusal>,
    counters: Counters,
    journal: Journal,
    /// The name of the network the running scan looks for, and its length; 0 when it looks for none.
    target: [u8; SSID_MAX],
    target_len: usize,
    bring_up: BringUp,
    /// When the bring-up began, and the instant it must be up by.
    bring_up_start: Micros,
    bring_up_deadline: Micros,
    narration: Option<Narration>,
    seed_source: Option<fn() -> Option<u32>>,
    /// Whether the driver took a disconnect whose disassociation has not yet gone out.
    leaving: bool,
    /// Whether the chip's power was taken and no bring-up has begun since: the driver made anew with
    /// the power hands back nothing the old one was asked for, so an up then is not this radio's.
    powered_off: bool,
}

impl<R, C> Station<R, C> {
    /// A station over `radio`, timed by `clock`.
    pub const fn new(radio: R, clock: C) -> Self {
        Station {
            radio,
            clock,
            next_poll: 0,
            on_interrupt: false,
            rx: [0; ETHERNET_MAX],
            rx_len: 0,
            address: None,
            refusal: None,
            leaving: false,
            powered_off: false,
            counters: Counters { received: 0, dropped: 0, sent: 0, link_losses: 0 },
            journal: Journal {
                failure: None,
                failure_link: None,
                failures: 0,
                joined: None,
                joins: 0,
                disconnects: 0,
                scans: 0,
                sighting: None,
                capabilities: None,
            },
            target: [0; SSID_MAX],
            target_len: 0,
            bring_up: BringUp::Off,
            bring_up_start: 0,
            bring_up_deadline: 0,
            narration: None,
            seed_source: None,
        }
    }

    /// What the station has seen of the driver's requests.
    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    /// Whether a named scan still holds the caller's name, until its end outcome arrives.
    pub fn scan_pending(&self) -> bool {
        self.target_len != 0
    }

    /// Where the bring-up is.
    pub fn bring_up_state(&self) -> BringUp {
        self.bring_up
    }

    /// Shows a bring-up started with [`Station::start_bring_up`] to `narration` as it goes.
    pub fn narrate_with(&mut self, narration: Narration) {
        self.narration = Some(narration);
    }

    /// Installs the hardware seed source before the radio starts. It is asked at each start of the
    /// radio, after the attach request is accepted, since the attach makes the driver's station
    /// anew; `None` leaves the driver's rests without spread. Later calls cannot reseed a running or
    /// failed radio.
    pub fn seed_with(&mut self, source: fn() -> Option<u32>) {
        if self.bring_up == BringUp::Off {
            self.seed_source = Some(source);
        }
    }

    /// The radio.
    pub fn radio(&self) -> &R {
        &self.radio
    }

    /// The chip's own address, once the radio came up: the interface's hardware address.
    pub fn address(&self) -> Option<[u8; 6]> {
        self.address
    }

    /// The refusal that stopped the driver, once one has; the station polls it no further.
    pub fn refusal(&self) -> Option<Refusal> {
        self.refusal
    }

    /// Whether the driver took a disconnect whose disassociation has not yet gone out: the driver
    /// drops the network at once and sends the disassociation on the polls that follow.
    pub fn leaving(&self) -> bool {
        self.leaving
    }

    /// Whether the chip may be powered: a bring-up began since the station was built or last powered
    /// off, or the radio is up, whoever brought it up.
    pub fn started(&self) -> bool {
        self.bring_up != BringUp::Off || self.address.is_some()
    }

    /// What the station has counted.
    pub fn counters(&self) -> Counters {
        self.counters
    }
}

impl<R: Radio, C: Clock> Station<R, C> {
    /// Whether the link is up.
    pub fn link_up(&self) -> bool {
        self.radio.link() == LinkState::Up
    }

    /// The link's state.
    pub fn link(&self) -> LinkState {
        self.radio.link()
    }

    /// Whether a frame the stack staged waits for the chip to take it.
    pub fn sending(&self) -> bool {
        self.radio.sending()
    }

    /// Poll the driver while it is due, for at most [`POLLS_PER_CALL`] polls, stopping at a frame.
    /// The stack's calls pump by themselves; a caller with no stack running calls this to keep the
    /// link serviced. Each outcome of a bring-up under way is shown to the narration, if one was
    /// given.
    pub fn service(&mut self) {
        for _ in 0..POLLS_PER_CALL {
            if !self.due() {
                return;
            }
            let starting = matches!(self.bring_up, BringUp::Starting { .. });
            let wake = self.radio.poll(&mut self.clock);
            let outcome = self.settle(wake);
            if let (true, Some(outcome), Some(narration)) = (starting, outcome, self.narration) {
                narration(Ok(outcome), self.clock.now_us().saturating_sub(self.bring_up_start));
            }
            if let Some(Outcome::Frame { .. }) = outcome {
                return;
            }
            if let BringUp::Starting { asked: false, .. } = self.bring_up {
                return;
            }
        }
    }

    /// Whether the driver should be polled now.
    fn due(&mut self) -> bool {
        if self.refusal.is_some() {
            return false;
        }
        if self.radio.sending() {
            return true;
        }
        self.clock.now_us() >= self.next_poll || (self.on_interrupt && self.radio.interrupt())
    }

    /// Record when `wake` asks to be polled next, and take its outcome in, if it carries one.
    fn settle(&mut self, wake: Wake) -> Option<Outcome> {
        let now = self.clock.now_us();
        let (next, on_interrupt) = match wake {
            Wake::Again | Wake::Done(_) => (now, false),
            Wake::At(at) => (at, false),
            Wake::Irq(at) => (at, true),
            Wake::Idle => (now.saturating_add(SERVICE_POLL_US), true),
        };
        self.next_poll = next;
        self.on_interrupt = on_interrupt;
        let Wake::Done(outcome) = wake else { return None };
        match outcome {
            Outcome::Frame { len } => {
                if self.rx_len == 0 {
                    let frame = self.radio.frame();
                    let len = len.min(frame.len());
                    self.rx[..len].copy_from_slice(&frame[..len]);
                    self.rx_len = len;
                } else {
                    self.counters.dropped = self.counters.dropped.wrapping_add(1);
                }
            }
            Outcome::Up { address } if !self.powered_off => self.address = Some(address),
            Outcome::LinkLost(_) => self.counters.link_losses = self.counters.link_losses.wrapping_add(1),
            Outcome::Refused(refusal) => self.refusal = Some(refusal),
            Outcome::JoinFailed(failure) => {
                self.journal.failure = Some(failure);
                self.journal.failure_link = Some(self.radio.link());
                self.journal.failures = self.journal.failures.wrapping_add(1);
            }
            Outcome::Joined { bssid } => {
                self.journal.joined = Some(bssid);
                self.journal.joins = self.journal.joins.wrapping_add(1);
            }
            Outcome::Disconnected => {
                self.journal.disconnects = self.journal.disconnects.wrapping_add(1);
                self.leaving = false;
            }
            Outcome::ScanRecord(record) => self.sighted(record),
            Outcome::ScanDone { .. } => {
                self.target_len = 0;
                self.journal.scans = self.journal.scans.wrapping_add(1);
            }
            Outcome::Capabilities(capabilities) => self.journal.capabilities = Some(capabilities),
            _ => {}
        }
        if let BringUp::Starting { rung, asked: true } = self.bring_up {
            let next = match (rung, outcome) {
                (Rung::Attach, Outcome::Attached { .. }) => Some(BringUp::Starting { rung: Rung::Upload, asked: false }),
                (Rung::Upload, Outcome::Uploaded { .. }) => Some(BringUp::Starting { rung: Rung::Open, asked: false }),
                (Rung::Open, Outcome::Ready { .. }) => Some(BringUp::Starting { rung: Rung::Up, asked: false }),
                (Rung::Up, Outcome::Up { .. }) => Some(BringUp::Up),
                _ => None,
            };
            if let Some(next) = next {
                self.bring_up = next;
            }
        }
        Some(outcome)
    }

    /// Takes a scan record into the sighting when it is a record of the network the scan looks for.
    fn sighted(&mut self, record: ScanRecord) {
        if self.target_len == 0 || record.ssid() != &self.target[..self.target_len] {
            return;
        }
        let advertised = record.security;
        let sighting = self.journal.sighting.get_or_insert(Sighting {
            strongest: record,
            wpa2: false,
            wpa3: false,
            open: false,
            sae: false,
            advertised,
        });
        if record.rssi > sighting.strongest.rssi {
            sighting.strongest = record;
            sighting.advertised = advertised;
        }
        sighting.wpa2 |= advertised.compatible(Security::Wpa2Psk);
        sighting.wpa3 |= advertised.compatible(Security::Wpa3Sae);
        sighting.open |= advertised.compatible(Security::Open);
        sighting.sae |= advertised.rsne && advertised.sae;
    }

    /// Whether the driver could take a frame the stack stages now.
    fn can_stage(&self) -> bool {
        self.radio.ready() && self.radio.link() == LinkState::Up && !self.radio.sending()
    }

    /// Pump the driver until it hands back an outcome `want` accepts, stopping at a refusal, at a
    /// failure `fails` names, or at `deadline`. Every outcome is shown to `seen` with the
    /// microseconds since `start`.
    fn await_outcome(
        &mut self,
        start: Micros,
        deadline: Micros,
        seen: &mut dyn FnMut(Outcome, Micros),
        want: impl Fn(&Outcome) -> bool,
        fails: impl Fn(&Outcome, LinkState) -> Option<Stop>,
    ) -> Result<Outcome, Stop> {
        loop {
            if let Some(refusal) = self.refusal {
                return Err(Stop::Refused(refusal));
            }
            if self.clock.now_us() >= deadline {
                return Err(Stop::TimedOut);
            }
            if !self.due() {
                continue;
            }
            let wake = self.radio.poll(&mut self.clock);
            let Some(outcome) = self.settle(wake) else { continue };
            seen(outcome, self.clock.now_us().saturating_sub(start));
            if want(&outcome) {
                return Ok(outcome);
            }
            if let Some(stop) = fails(&outcome, self.radio.link()) {
                return Err(stop);
            }
        }
    }
}

impl<'b, R: Control<'b>, C: Clock> Station<R, C> {
    /// Start taking the chip from power-up to a raised radio -- the bus attached and the chip
    /// identified, the images uploaded and the firmware started, the control path opened with the
    /// firmware's version checked, the radio up -- within `timeout_us`, and return at once. The
    /// station's own polls carry each rung's outcome in, and [`Station::advance_bring_up`] makes the
    /// request of the rung after it, so the bring-up goes on beside whatever pumps the station.
    /// Returns whether it is under way or done; a bring-up is started once, and one that stopped
    /// short stays stopped.
    pub fn start_bring_up(&mut self, images: Images<'b>, timeout_us: Micros) -> bool {
        match self.bring_up {
            BringUp::Off => {}
            BringUp::Starting { .. } | BringUp::Up => return true,
            BringUp::Stopped(_) => return false,
        }
        let start = self.clock.now_us();
        self.bring_up_start = start;
        self.bring_up_deadline = start.saturating_add(timeout_us);
        self.powered_off = false;
        self.bring_up = BringUp::Starting { rung: Rung::Attach, asked: false };
        self.advance_bring_up(images);
        !matches!(self.bring_up, BringUp::Stopped(_))
    }

    /// Moves a bring-up under way on: makes the request of a rung whose outcome has not yet been
    /// asked for, and ends it at a refusal or at its deadline. Called after each pump of the station;
    /// it does nothing before a bring-up is started or after it ended.
    pub fn advance_bring_up(&mut self, images: Images<'b>) {
        let BringUp::Starting { rung, asked } = self.bring_up else { return };
        let stop = if let Some(refusal) = self.refusal {
            Some(Stop::Refused(refusal))
        } else if self.clock.now_us() >= self.bring_up_deadline {
            Some(Stop::TimedOut)
        } else if asked {
            return;
        } else {
            let (taken, request) = match rung {
                Rung::Attach => (self.radio.attach(), "attach"),
                Rung::Upload => (self.radio.upload(images.firmware, images.settings), "upload"),
                Rung::Open => (self.radio.open(images.regulatory, images.version), "open"),
                Rung::Up => (self.radio.up(), "up"),
            };
            if taken {
                if rung == Rung::Attach {
                    // Attach replaces the driver's station, so its seed must follow that request,
                    // at every start of the radio.
                    if let Some(seed) = self.seed_source.and_then(|source| source()) {
                        self.radio.seed(seed);
                    }
                }
                self.bring_up = BringUp::Starting { rung, asked: true };
                self.due_now();
                return;
            }
            Some(Stop::Rejected(request))
        };
        if let Some(stop) = stop {
            self.bring_up = BringUp::Stopped(stop);
            if let Some(narration) = self.narration {
                narration(Err(stop), self.clock.now_us().saturating_sub(self.bring_up_start));
            }
        }
    }

    /// Take the chip from power-up to a raised radio, as [`Station::start_bring_up`] does, waiting
    /// for it here, within `timeout_us`. Returns the chip's own address. Every outcome on the way is
    /// shown to `seen`, with the microseconds since the call began, and not to the narration.
    pub fn bring_up(
        &mut self,
        images: Images<'b>,
        timeout_us: Micros,
        seen: &mut dyn FnMut(Outcome, Micros),
    ) -> Result<[u8; 6], Stop> {
        let narration = self.narration.take();
        let start = self.clock.now_us();
        self.start_bring_up(images, timeout_us);
        let ended = loop {
            match self.bring_up {
                BringUp::Starting { .. } => {}
                BringUp::Up => break self.address.ok_or(Stop::TimedOut),
                BringUp::Stopped(stop) => break Err(stop),
                BringUp::Off => break Err(Stop::Rejected("attach")),
            }
            if self.due() {
                let wake = self.radio.poll(&mut self.clock);
                if let Some(outcome) = self.settle(wake) {
                    seen(outcome, self.clock.now_us().saturating_sub(start));
                }
            }
            self.advance_bring_up(images);
        };
        self.narration = narration;
        ended
    }

    /// Join the network named `ssid` with `credential`, waiting up to `timeout_us` for the link.
    /// Returns the access point's address. A failure the driver retries is shown to `seen` and
    /// waited through; one it does not retry ends the join at once.
    pub fn join(
        &mut self,
        ssid: &'b [u8],
        credential: Credential<'b>,
        timeout_us: Micros,
        seen: &mut dyn FnMut(Outcome, Micros),
    ) -> Result<[u8; 6], Stop> {
        let start = self.clock.now_us();
        let deadline = start.saturating_add(timeout_us);
        if !self.radio.join(ssid, credential) {
            return Err(Stop::Rejected("join"));
        }
        self.next_poll = start;
        // A failed attempt that leaves the network held is retried by the driver's link machine;
        // one that detaches it is final.
        let final_failure = |outcome: &Outcome, link: LinkState| match outcome {
            Outcome::JoinFailed(failure) if link == LinkState::Detached => Some(Stop::JoinFailed(*failure)),
            _ => None,
        };
        match self.await_outcome(start, deadline, seen, |o| matches!(o, Outcome::Joined { .. }), final_failure)? {
            Outcome::Joined { bssid } => Ok(bssid),
            _ => Err(Stop::TimedOut),
        }
    }

    /// Drop the network. The disassociation goes out on the polls that follow, and
    /// [`Station::leaving`] says so until it has. A disconnect the driver refuses leaves the
    /// driver's next poll where its last wake put it.
    pub fn disconnect(&mut self) -> bool {
        let taken = self.radio.disconnect();
        if taken {
            self.due_now();
        }
        self.leaving |= taken;
        taken
    }

    /// Start a join of the network named `ssid` with `credential` and return at once; the polls that
    /// follow carry it, and the [`Journal`] records how each attempt ends. Returns whether the driver
    /// took the request.
    pub fn start_join(&mut self, ssid: &'b [u8], credential: Credential<'b>) -> bool {
        self.due_now();
        self.radio.join(ssid, credential)
    }

    /// Start a scan that looks for the network named `ssid`, and return at once; when the scan ends,
    /// the [`Journal`]'s sighting holds what it saw of that network. Returns whether the driver took
    /// the request.
    pub fn start_scan(&mut self, ssid: &'b [u8]) -> bool {
        let len = ssid.len();
        if !(1..=SSID_MAX).contains(&len) || self.scan_pending() {
            return false;
        }
        self.target[..len].copy_from_slice(ssid);
        self.journal.sighting = None;
        self.due_now();
        let accepted = self.radio.scan_for(ssid);
        self.target_len = if accepted { len } else { 0 };
        accepted
    }

    /// Ask the firmware for its features and return at once; the [`Journal`] records the answer.
    /// Returns whether the driver took the request.
    pub fn start_capabilities(&mut self) -> bool {
        self.due_now();
        self.radio.capabilities()
    }

    /// Takes the chip's power away, whatever the driver is doing, and puts the station back as it
    /// was built: no bring-up, no address, no refusal, no frame held and no scan. The journal's
    /// counts and the station's counters go on, so a caller comparing them never reads an outcome
    /// from before as a new one; what the chip's firmware answered goes with the chip. Until a
    /// bring-up begins, an up the driver hands back is not the radio's. A later bring-up powers the
    /// chip again from off.
    pub fn power_off(&mut self) {
        self.radio.power_off();
        self.next_poll = self.clock.now_us();
        self.on_interrupt = false;
        self.rx_len = 0;
        self.address = None;
        self.refusal = None;
        self.leaving = false;
        self.powered_off = true;
        self.target_len = 0;
        self.bring_up = BringUp::Off;
        self.journal = Journal {
            failure: None,
            failure_link: None,
            joined: None,
            sighting: None,
            capabilities: None,
            ..self.journal
        };
    }

    /// Poll the driver at the next chance: a request just made has work for it.
    fn due_now(&mut self) {
        self.next_poll = self.clock.now_us();
    }
}

/// The receive token: the frame the station copied out of the driver.
pub struct Receive<'a> {
    frame: &'a [u8],
}

impl RxToken for Receive<'_> {
    fn consume<T, F>(self, f: F) -> T
    where
        F: FnOnce(&[u8]) -> T,
    {
        f(self.frame)
    }
}

/// The transmit token: a slot in the driver's transmit buffer, staged when the stack fills it and
/// written then, or by the next poll while the chip's window is closed.
pub struct Transmit<'a, R> {
    radio: &'a mut R,
    sent: &'a mut u32,
    refusal: &'a mut Option<Refusal>,
}

impl<R: Radio> TxToken for Transmit<'_, R> {
    fn consume<T, F>(self, len: usize, f: F) -> T
    where
        F: FnOnce(&mut [u8]) -> T,
    {
        let slot = self
            .radio
            .stage(len)
            .expect("a transmit token is handed out only while a frame of the stated unit can be staged");
        let result = f(slot);
        *self.sent = self.sent.wrapping_add(1);
        if let Err(refusal) = self.radio.flush() {
            *self.refusal = Some(refusal);
        }
        result
    }
}

impl<R: Radio, C: Clock> Device for Station<R, C> {
    type RxToken<'a>
        = Receive<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = Transmit<'a, R>
    where
        Self: 'a;

    /// Pump the driver, then hand the stack the frame it delivered with a token for the reply --
    /// while the driver could take that reply. A frame that waits keeps its place, and the pump
    /// that writes the staged frame ahead of it goes on.
    fn receive(&mut self, _timestamp: Instant) -> Option<(Receive<'_>, Transmit<'_, R>)> {
        self.service();
        if self.rx_len == 0 || !self.can_stage() {
            return None;
        }
        let len = core::mem::take(&mut self.rx_len);
        self.counters.received = self.counters.received.wrapping_add(1);
        let Station { radio, rx, counters, refusal, .. } = self;
        Some((
            Receive { frame: &rx[..len] },
            Transmit { radio, sent: &mut counters.sent, refusal },
        ))
    }

    /// A token while the driver could take a frame now, pumping it first if it could not.
    fn transmit(&mut self, _timestamp: Instant) -> Option<Transmit<'_, R>> {
        if !self.can_stage() {
            self.service();
            if !self.can_stage() {
                return None;
            }
        }
        let Station { radio, counters, refusal, .. } = self;
        Some(Transmit { radio, sent: &mut counters.sent, refusal })
    }

    /// Ethernet, a unit of 1,514 bytes, a burst of one, every checksum the stack's.
    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = ETHERNET_MAX;
        capabilities.max_burst_size = Some(1);
        capabilities.checksum = ChecksumCapabilities::default();
        capabilities
    }
}

/// A station borrowed for as long as a backend holds it: what a firmware hands a backend that the
/// firmware rebuilds for every program while the station lives on.
impl<R: Radio, C: Clock> Device for &mut Station<R, C> {
    type RxToken<'a>
        = Receive<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = Transmit<'a, R>
    where
        Self: 'a;

    fn receive(&mut self, timestamp: Instant) -> Option<(Receive<'_>, Transmit<'_, R>)> {
        (**self).receive(timestamp)
    }

    fn transmit(&mut self, timestamp: Instant) -> Option<Transmit<'_, R>> {
        (**self).transmit(timestamp)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        (**self).capabilities()
    }
}
