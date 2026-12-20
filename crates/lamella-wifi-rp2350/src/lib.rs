//! The Wi-Fi of an RP2350 board whose CYW43439 radio is on GPIO 23, 24, 25 and 29, as it is on the
//! Raspberry Pi Pico 2 W, the Pimoroni Pico Plus 2 W and the Pimoroni Pico LiPo 2 XL W. This crate
//! puts the radio's driver, its firmware images and a TCP/IP stack together. Whoever runs on the
//! board, an interpreter firmware or a program compiled ahead of time, describes the board to it
//! ([`Board`]): the two clocks, the hardware random numbers and the place where the board stores its
//! network.
//!
//! Three calls follow a program:
//!
//! - [`program_start`] applies what the stored network says about a program's start. The radio stays
//!   off, or it starts and joins that network.
//! - [`program_network`] gives the program its TCP/IP stack. Each pass of that stack also runs the
//!   radio, so nothing else has to be scheduled and no interrupt is used.
//! - [`program_end`] leaves the network and turns the radio off, so the next program finds the radio
//!   as the first one did.
//!
//! Nothing here waits for the radio or for the network. A program starts at once, and a program that
//! needs the network waits for it itself.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::boxed::Box;
use core::ptr::{NonNull, addr_of, addr_of_mut};

use lamella_net_core::wifi::WifiControl;
use lamella_net_smoltcp::{IpSetup, NetConfig, SmoltcpNet};
use lamella_wifi_cyw4343x::gspi::Gspi;
use lamella_wifi_cyw4343x::rp2350::PioWire;
use lamella_wifi_cyw4343x::{Clock, Micros};
use lamella_wifi_cyw4343x_smoltcp::controller::{Controller, CredentialSlot};
use lamella_wifi_cyw4343x_smoltcp::{Chip, Images, Station};

/// The network that [`program_network`] returns: the sockets and the name lookups of one program.
pub use lamella_net_core::NetBackend;
/// The network a board stores: its record, and [`record::RecordStore`], the trait of the storage that
/// holds it.
pub use lamella_wifi_cyw4343x_smoltcp::record;

#[cfg(test)]
mod tests;

/// The board, as the radio and the TCP/IP stack over it use it.
pub struct Board {
    /// The rate of the system clock in hertz, as read from the clock tree. The bus to the radio runs
    /// on it (RP2350 datasheet, 11.5.5: "PIO runs off the system clock").
    pub clk_sys_hz: u32,
    /// The time in microseconds since a moment that stays the same until the next reset. The radio's
    /// driver measures every wait with it.
    pub now_us: fn() -> u64,
    /// The same clock in milliseconds. The TCP/IP stack measures its timeouts with it.
    pub now_ms: fn() -> u64,
    /// Fills the buffer from the chip's random number generator. It answers `false` when the
    /// generator gave no numbers, and the buffer is then not used.
    pub fill_random: fn(&mut [u8]) -> bool,
    /// The place where the board stores its network.
    pub records: Box<dyn record::RecordStore>,
}

/// The radio's controller: the driver over the PIO, timed by the board's clock, with the board's
/// stored network and a buffer for the credential in use.
type WifiController =
    Controller<'static, Chip<'static, Gspi<PioWire>>, BoardClock, Box<dyn record::RecordStore>, Slot>;

/// The radio's firmware, its settings and its regulatory data, which the build script downloaded and
/// checked against their pinned hashes.
#[cfg(target_os = "none")]
const IMAGES: Images<'static> = Images {
    firmware: include_bytes!(concat!(env!("OUT_DIR"), "/wifi-images/wifi-fw.bin")),
    settings: include_bytes!(concat!(env!("OUT_DIR"), "/wifi-images/wifi-settings.img")),
    regulatory: include_bytes!(concat!(env!("OUT_DIR"), "/wifi-images/wifi-clm.blob")),
    version: env!("LAMELLA_WIFI_VERSION").as_bytes(),
};

/// A build for a computer has no radio, so it carries no images.
#[cfg(not(target_os = "none"))]
const IMAGES: Images<'static> = Images { firmware: &[], settings: &[], regulatory: &[], version: &[] };

/// How long the radio's start may take. About a second is usual: the bus is brought up, the firmware
/// is written to the radio and started, and the radio answers.
const BRING_UP_US: Micros = 10_000_000;

/// How many times the clock is read before it counts as stopped.
const CLOCK_READS: u32 = 100_000;

/// The hardware address that a stack is made with while the radio has not told its own: locally
/// administered and unicast. The stack takes the radio's own address before it sends a frame.
const PLACEHOLDER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0];

/// The size of each connection's receive buffer and of its send buffer, in bytes.
const TCP_BUFFER: usize = 2048;

/// The board's microsecond clock as the radio's driver reads it.
struct BoardClock {
    now_us: fn() -> u64,
}

impl Clock for BoardClock {
    fn now_us(&mut self) -> Micros {
        (self.now_us)()
    }

    fn delay_us(&mut self, us: u32) {
        let end = (self.now_us)().saturating_add(Micros::from(us));
        while (self.now_us)() < end {}
    }
}

/// The longest network name and the longest secret that the slot holds.
const SLOT_SSID: usize = 32;
const SLOT_SECRET: usize = 128;

/// The place for a join's name and secret: one buffer that stays for the board's whole life, because the
/// driver reads them there for as long as it uses the network. It is overwritten with zeros as soon as
/// the driver lets the network go.
struct Slot(NonNull<[u8; SLOT_SSID + SLOT_SECRET]>);

impl Slot {
    fn new() -> Self {
        Slot(NonNull::from(Box::leak(Box::new([0; SLOT_SSID + SLOT_SECRET]))))
    }
}

#[allow(unsafe_code)]
impl CredentialSlot<'static> for Slot {
    fn park(&mut self, ssid: &[u8], secret: &[u8]) -> (&'static [u8], &'static [u8]) {
        let ssid_len = ssid.len().min(SLOT_SSID);
        let secret_len = secret.len().min(SLOT_SECRET);
        // SAFETY: the controller parks only while the driver holds no view of the slot, which is the
        // trait's contract. So nobody reads the buffer while it is written, and the two views made
        // after the copy are the only ones until the next park or wipe. Both lengths are cut to the
        // buffer's parts, and the buffer is never freed.
        unsafe {
            let base = self.0.as_ptr().cast::<u8>();
            core::ptr::write_bytes(base, 0, SLOT_SSID + SLOT_SECRET);
            core::ptr::copy_nonoverlapping(ssid.as_ptr(), base, ssid_len);
            core::ptr::copy_nonoverlapping(secret.as_ptr(), base.add(SLOT_SSID), secret_len);
            (
                core::slice::from_raw_parts(base, ssid_len),
                core::slice::from_raw_parts(base.add(SLOT_SSID), secret_len),
            )
        }
    }

    fn wipe(&mut self) {
        // SAFETY: the controller wipes only once the driver holds no view of the slot, which is the
        // trait's contract. The writes are volatile, so the compiler keeps them although nothing reads
        // the zeros.
        unsafe {
            let base = self.0.as_ptr().cast::<u8>();
            for at in 0..SLOT_SSID + SLOT_SECRET {
                core::ptr::write_volatile(base.add(at), 0);
            }
        }
    }
}

/// What the board keeps for its whole life, from the first [`program_start`].
struct Radio {
    controller: WifiController,
    now_ms: fn() -> u64,
}

/// Whether [`program_start`] has been called, and so whether the board has been asked for its radio.
static mut ASKED: bool = false;

/// The radio, or `None` before the first [`program_start`] and on a board whose clock is stopped.
static mut RADIO: Option<&'static mut Radio> = None;

/// The board's random numbers. They have a static of their own because the radio's driver asks for its
/// seed through a plain function, while the radio above is borrowed.
static mut FILL_RANDOM: Option<fn(&mut [u8]) -> bool> = None;

/// The radio's part of a program's start. Call it once for every program, before
/// [`program_network`]. It waits for nothing.
///
/// The first call makes the radio's controller from `board`, and the controller keeps it. Later calls
/// drop the `board` they are given. The controller is allocated and stays for the board's
/// whole life, so make the first call where such a block may stay.
///
/// Every call applies what the stored network says about a program's start. If the board joins it by
/// itself, the radio starts here, and the passes of the program's stack carry the start and the join on
/// beside the program. Otherwise the radio stays off until the program joins a network.
///
/// A board whose clock is stopped gets no controller, because every wait of the driver would then last
/// for ever. Its programs run without a network.
///
/// # Safety
///
/// Every function of this crate with a safety section must be called from one thread, on one core, and
/// not from an interrupt. The network of the program before, which [`program_network`] returned, must
/// have been dropped.
#[allow(unsafe_code)]
pub unsafe fn program_start(board: Board) {
    // SAFETY: the caller guarantees that nothing else runs in this crate and that no network is alive,
    // so nobody else uses the two statics.
    unsafe {
        if !ASKED {
            ASKED = true;
            FILL_RANDOM = Some(board.fill_random);
            RADIO = make_radio(board);
        }
        if let Some(radio) = (*addr_of_mut!(RADIO)).as_deref_mut() {
            radio.controller.program_start();
        }
    }
}

/// The radio that `board` describes, or `None` if its clock is stopped. Nothing is written to the
/// hardware here: the radio's power comes with the first join.
fn make_radio(board: Board) -> Option<&'static mut Radio> {
    if !clock_runs(board.now_us) {
        return None;
    }
    let bus = Gspi::new(PioWire::new(board.clk_sys_hz));
    let station = Station::new(Chip::new(bus), BoardClock { now_us: board.now_us });
    let mut controller = Controller::new(station, board.records, Slot::new()).with_images(IMAGES, BRING_UP_US);
    controller.station_mut().seed_with(hardware_seed);
    Some(Box::leak(Box::new(Radio { controller, now_ms: board.now_ms })))
}

/// Whether the clock moves within [`CLOCK_READS`] readings.
fn clock_runs(now_us: fn() -> u64) -> bool {
    let start = now_us();
    (0..CLOCK_READS).any(|_| now_us() != start)
}

/// Fills `buffer` from the chip's random number generator, and answers whether it did.
#[allow(unsafe_code)]
fn fill_random(buffer: &mut [u8]) -> bool {
    // SAFETY: only the first `program_start` writes this word, before it makes the radio that asks for
    // random numbers.
    let fill = unsafe { *addr_of!(FILL_RANDOM) };
    fill.is_some_and(|fill| fill(buffer))
}

/// The seed for the radio's driver, which spreads its next attempts after a refused password. `None`
/// if the generator gives no numbers: the attempts are then not spread, and no weaker number takes the
/// seed's place.
fn hardware_seed() -> Option<u32> {
    let mut word = [0; 4];
    fill_random(&mut word).then(|| u32::from_le_bytes(word))
}

/// The seed for a program's stack, which takes its first local port, the first sequence number of every
/// connection and the numbers of its name queries from it. It comes from the chip's random number
/// generator. If the generator gives no numbers, the board's hardware address and the time take its
/// place.
fn stack_seed(address: Option<[u8; 6]>, now_ms: u64) -> u64 {
    let mut seed = [0; 8];
    if fill_random(&mut seed) {
        return u64::from_le_bytes(seed);
    }
    let address = address.unwrap_or_default();
    u64::from(u32::from_le_bytes([address[2], address[3], address[4], address[5]])) ^ now_ms
}

/// The network of one program: a TCP/IP stack over the radio, which gets its address by DHCP and also
/// lends the radio to the program's Wi-Fi classes. `None` if the board has no radio to give, because
/// [`program_start`] was not called or found the clock stopped.
///
/// The stack is there whatever the radio does, also while it is off. It takes the radio's own hardware
/// address as soon as the radio has told it, and asks for an IP address each time the radio has joined
/// a network.
///
/// `would_block_grace_ms` is how long an operation that cannot complete yet goes on running the stack
/// before it says so. Give 0 if the runtime then waits in the stack's own poll. Give a few
/// milliseconds if the program's only way to wait is to ask again
/// ([`NetConfig::would_block_grace_ms`]).
///
/// # Safety
///
/// As [`program_start`], and the network returned must be dropped before the next call of
/// [`program_start`], [`program_network`] or [`program_end`].
#[allow(unsafe_code)]
#[must_use]
pub unsafe fn program_network(would_block_grace_ms: u64) -> Option<Box<dyn NetBackend>> {
    // SAFETY: the caller guarantees that nothing else runs in this crate and that no network is alive,
    // so this borrow of the radio is the only one until the network returned here is dropped.
    let radio = unsafe { (*addr_of_mut!(RADIO)).as_deref_mut() }?;
    let address = radio.controller.station().address();
    let mut config = NetConfig::new(address.unwrap_or(PLACEHOLDER_MAC), IpSetup::Dhcp);
    config.tcp_rx_buffer = TCP_BUFFER;
    config.tcp_tx_buffer = TCP_BUFFER;
    config.listen_backlog = 1;
    config.would_block_grace_ms = would_block_grace_ms;
    let seed = stack_seed(address, (radio.now_ms)());
    Some(Box::new(SmoltcpNet::new(&mut radio.controller, config, radio.now_ms, seed).with_wifi(wifi_of)))
}

/// The radio inside the device that a program's stack holds, for the program's Wi-Fi classes.
fn wifi_of<'a>(device: &'a mut &'static mut WifiController) -> &'a mut dyn WifiControl {
    &mut **device
}

/// The radio's part of a program's end, whether the program returned, was stopped or failed. The board
/// leaves the network and turns the radio off, and the next program's start or its join turns it on
/// again. This takes a quarter of a second at most. That long it waits for the radio to say that it has
/// left, and then it turns the radio off whatever the radio answered.
///
/// `meanwhile` runs on every pass of that wait. It is for work of the caller's own that cannot stop for
/// a quarter of a second, such as reading a serial port: the RP2350's UART holds 32 characters (RP2350
/// datasheet, 12.1.2.5), which arrive in under 3 ms at 115,200 baud, and it loses the next one while it
/// is full (12.1.3.2.4).
///
/// Do not call it on a board that is given its next program over this network, because the board must
/// then stay on it.
///
/// # Safety
///
/// As [`program_start`]. `meanwhile` must not call this crate.
#[allow(unsafe_code)]
pub unsafe fn program_end(meanwhile: &mut dyn FnMut()) {
    // SAFETY: the caller guarantees that nothing else runs in this crate and that no network is alive,
    // so nobody else uses the radio.
    if let Some(radio) = unsafe { (*addr_of_mut!(RADIO)).as_deref_mut() } {
        radio.controller.power_off_with(meanwhile);
    }
}

/// Takes the radio's power away at once. Call it before every reset that the program or the firmware
/// makes. The radio would otherwise stay on and joined through the reset and after it.
///
/// It writes one register and reads none, so a fault handler may call it. The register is the SIO's
/// GPIO_OUT_CLR (RP2350 datasheet, 3.1.11: "Perform an atomic bit-clear on GPIO_OUT"), and the line
/// follows it while the pin belongs to the SIO (3.1.3). After a reset the pin belongs to nothing, and
/// [`power_off_at_start`] takes the power away then.
#[cfg(target_os = "none")]
#[allow(unsafe_code)]
pub fn lower_power_line() {
    use lamella_wifi_cyw4343x::rp2350::{PIN_POWER, SIO, SIO_GPIO_OUT_CLR};
    // SAFETY: the address is the SIO's clear register of the part this build is for, and a write to it
    // changes no pin but the radio's power line.
    unsafe { core::ptr::write_volatile((SIO + SIO_GPIO_OUT_CLR) as *mut u32, 1 << PIN_POWER) };
}

/// Takes the radio's power away at the start of the board. Call it once after every reset, before the
/// first [`program_start`].
///
/// A debug probe can reset the processor while the radio is on, and the radio stays on then. The chip's
/// boot ROM isolates every pad before it resets the pins' registers, so the pad goes on driving the
/// power line high, although the registers read as if nothing drove it. This sets the pin up as an
/// output that is low, which is how the radio's driver keeps the radio off. Then it takes the pad's
/// isolation off, and the line falls.
#[cfg(target_os = "none")]
#[allow(unsafe_code)]
pub fn power_off_at_start() {
    use lamella_wifi_cyw4343x::rp2350::{
        ATOMIC_CLR, RESET, RESET_DONE, RESET_IO_BANK0, RESET_PADS_BANK0, RESETS,
    };
    const BANKS: u32 = RESET_IO_BANK0 | RESET_PADS_BANK0;
    /// Both banks leave their reset within a few cycles. The limit only keeps a broken part from
    /// stopping the board here.
    const POLLS: u32 = 10_000;

    // SAFETY: every address is a register of the part that this build is for. The writes let two blocks
    // out of reset, which leaves a block that is out of reset as it is, and change no pin but the radio's
    // power line.
    unsafe {
        core::ptr::write_volatile((RESETS + RESET + ATOMIC_CLR) as *mut u32, BANKS);
        for _ in 0..POLLS {
            if core::ptr::read_volatile((RESETS + RESET_DONE) as *const u32) & BANKS == BANKS {
                break;
            }
        }
        for (register, value) in POWER_OFF {
            core::ptr::write_volatile(register as *mut u32, value);
        }
    }
}

/// The writes of [`power_off_at_start`] to the power line's pin, in their order: the level and the
/// output enable in the SIO, the pin's function, and last the pad, without its isolation bit (RP2350
/// datasheet, 9.7).
#[cfg(any(target_os = "none", test))]
const POWER_OFF: [(usize, u32); 4] = {
    use lamella_wifi_cyw4343x::rp2350::{
        FUNCSEL_SIO, PAD_CONTROL_LINE, PIN_POWER, SIO, SIO_GPIO_OE_SET, SIO_GPIO_OUT_CLR, gpio_ctrl, pad,
    };
    [
        (SIO + SIO_GPIO_OUT_CLR, 1 << PIN_POWER),
        (SIO + SIO_GPIO_OE_SET, 1 << PIN_POWER),
        (gpio_ctrl(PIN_POWER), FUNCSEL_SIO),
        (pad(PIN_POWER), PAD_CONTROL_LINE),
    ]
};
