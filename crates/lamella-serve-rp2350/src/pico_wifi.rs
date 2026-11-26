//! The Wi-Fi of a board carrying the CYW43439 radio on the RP2350's four gSPI lines (GPIO 23, 24, 25
//! and 29, the same on the Pico 2 W, the Pico Plus 2 W and the Pico LiPo 2 XL W): the radio's
//! controller, made once and kept in a static for every program the firmware runs, as the network
//! device a program's stack drives and the Wi-Fi seam a program's classes reach. The radio stays off
//! until something asks for it: a program's start, when the network the board stores joins in the
//! background, or a program's join. Nothing waits for it: the program starts at once, and the passes
//! of its stack bring the radio up and join beside it. When a program ends, the board leaves the
//! network and powers the radio off, so each program finds the radio as the board's first program
//! found it; a reset -- after a fault, or one that takes the board back from a program -- lowers the
//! radio's power line first, and so does the board's start. The driver, its PIO engine, the station
//! and the controller that makes them one are their own crates; this file is only what is specific to
//! the firmware -- the images the build provided, the clock, the random seed, the slot the driver
//! reads a credential from, and the static it all lives in.

extern crate alloc;

use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, Ordering};

use lamella_net_core::wifi::WifiControl;
use lamella_wifi_cyw4343x::gspi::Gspi;
use lamella_wifi_cyw4343x::rp2350::PioWire;
use lamella_wifi_cyw4343x::{Clock, Micros};
use lamella_wifi_cyw4343x_smoltcp::controller::{Controller, CredentialSlot};
use lamella_wifi_cyw4343x_smoltcp::record::RecordStore;
use lamella_wifi_cyw4343x_smoltcp::{Chip, Images, Station};

#[path = "rp2350_wifi_seed.rs"]
mod seed;

/// The hardware generator's registers, reached only when the radio starts.
struct Part;

impl crate::rp2350_trng::Registers for Part {
    fn read(&mut self, address: usize) -> u32 {
        unsafe { core::ptr::read_volatile(address as *const u32) }
    }

    fn write(&mut self, address: usize, value: u32) {
        unsafe { core::ptr::write_volatile(address as *mut u32, value) };
    }
}

fn hardware_seed() -> Option<u32> {
    seed::read(&mut Part, &mut crate::systick_clock::now_ms)
}

/// The radio this firmware runs: the driver over the PIO engine, timed by the board's clock, with
/// the board's settings for its stored network and a static slot for the credential it holds.
pub type WifiController =
    Controller<'static, Chip<'static, Gspi<PioWire>>, BoardClock, Box<dyn RecordStore>, StaticSlot>;

/// The radio's images, downloaded by the build from the project that publishes them and checked
/// against their pinned hashes before this file was compiled.
const IMAGES: Images<'static> = Images {
    firmware: include_bytes!(concat!(env!("OUT_DIR"), "/wifi-images/wifi-fw.bin")),
    settings: include_bytes!(concat!(env!("OUT_DIR"), "/wifi-images/wifi-settings.img")),
    regulatory: include_bytes!(concat!(env!("OUT_DIR"), "/wifi-images/wifi-clm.blob")),
    version: env!("LAMELLA_WIFI_VERSION").as_bytes(),
};

/// How long the bring-up may take: about a second is usual (attach, upload with the bus tuned, the
/// control path, the radio).
const BRING_UP_US: Micros = 10_000_000;

/// The hardware address a stack is made with before the radio has read its own: locally
/// administered and unicast. The stack takes the radio's address before it sends a frame.
const PLACEHOLDER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0];

/// The board's microsecond clock: the SysTick fold every clock reading on this board goes through.
pub struct BoardClock;

impl Clock for BoardClock {
    fn now_us(&mut self) -> Micros {
        crate::systick_clock::now_us()
    }

    fn delay_us(&mut self, us: u32) {
        let end = crate::systick_clock::now_us().saturating_add(Micros::from(us));
        while crate::systick_clock::now_us() < end {}
    }
}

/// The longest name and secret the slot holds.
const SLOT_SSID: usize = 32;
const SLOT_SECRET: usize = 128;

/// The bytes the driver reads the held network's name and secret from, while it holds it.
static mut SLOT_BYTES: [u8; SLOT_SSID + SLOT_SECRET] = [0; SLOT_SSID + SLOT_SECRET];

/// The slot the controller parks a join's credential in: one static buffer, overwritten with zeros
/// as soon as the driver lets the network go.
pub struct StaticSlot;

impl CredentialSlot<'static> for StaticSlot {
    fn park(&mut self, ssid: &[u8], secret: &[u8]) -> (&'static [u8], &'static [u8]) {
        let ssid_len = ssid.len().min(SLOT_SSID);
        let secret_len = secret.len().min(SLOT_SECRET);
        unsafe {
            let base = core::ptr::addr_of_mut!(SLOT_BYTES).cast::<u8>();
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
        unsafe {
            let base = core::ptr::addr_of_mut!(SLOT_BYTES).cast::<u8>();
            for at in 0..SLOT_SSID + SLOT_SECRET {
                core::ptr::write_volatile(base.add(at), 0);
            }
        }
    }
}

static mut WIFI: Option<WifiController> = None;

/// The radio's part of a program's start, waiting for nothing: the controller is made the first time,
/// and the board's stored start setting is applied at every program's start. A network that joins in
/// the background powers the radio here, and the passes of the program's stack bring it up and join
/// beside the program; any other start leaves the radio off until the program joins a network.
/// `clk_sys_hz` is the system clock, which the PIO engine runs on (RP2350 datasheet 11.5.5: "PIO runs
/// off the system clock"), as the firmware read it off the clock tree; `records` is the board's
/// storage for its network, kept from the first call. State is available through the controller;
/// setup writes no console output.
pub fn start_wifi(clk_sys_hz: u32, records: Box<dyn RecordStore>) {
    static ATTEMPTED: AtomicBool = AtomicBool::new(false);
    if !ATTEMPTED.swap(true, Ordering::Relaxed) {
        make_controller(clk_sys_hz, records);
    }
    if let Some(wifi) = controller_mut() {
        wifi.program_start();
    }
}

/// Makes the radio's controller, unless the clock is stopped.
fn make_controller(clk_sys_hz: u32, records: Box<dyn RecordStore>) {
    let start = crate::systick_clock::now_us();
    let mut spins = 0u32;
    while crate::systick_clock::now_us() == start {
        spins += 1;
        if spins > 100_000 {
            return;
        }
    }
    let wifi = unsafe {
        (*core::ptr::addr_of_mut!(WIFI)).insert(
            Controller::new(
                Station::new(Chip::new(Gspi::new(PioWire::new(clk_sys_hz))), BoardClock),
                records,
                StaticSlot,
            )
            .with_images(IMAGES, BRING_UP_US),
        )
    };
    wifi.station_mut().seed_with(hardware_seed);
}

/// The radio's part of a program's end, whether the program returned, was stopped or failed: the
/// board leaves the network, waiting a quarter of a second at most for the radio to say it left, then
/// powers the radio off whatever it answered. The next program's start, or its join, powers it again.
/// A firmware calls it unless it serves the Lamella Link over the network, which the board must then
/// stay on to be given its next program. `meanwhile` runs on every pass of the wait for the radio:
/// work of the firmware's own that cannot stop for a quarter of a second, such as reading the UART,
/// whose receive queue holds 32 characters (RP2350 datasheet 12.1.2.5), under 3 ms at 115,200 baud,
/// and loses the next while it is full (12.1.3.2.4).
pub fn program_end(meanwhile: &mut dyn FnMut()) {
    if let Some(wifi) = controller_mut() {
        wifi.power_off_with(meanwhile);
    }
}

/// Lowers the radio's power line at once, through the SIO's clear register alone (RP2350 datasheet
/// 3.1.11, GPIO_OUT_CLR: "Perform an atomic bit-clear on GPIO_OUT"; the line follows it while the pin
/// has the SIO function, 3.1.3), for a path that resets the board -- a fault, a host taking the board
/// back from a program, a start from a reset -- and at the board's start, for a reset this firmware
/// did not make, such as a debug probe's. It reads nothing and touches nothing else, so a fault
/// handler may call it.
pub fn lower_power_line() {
    use lamella_wifi_cyw4343x::rp2350::{PIN_POWER, SIO, SIO_GPIO_OUT_CLR};
    unsafe { core::ptr::write_volatile((SIO + SIO_GPIO_OUT_CLR) as *mut u32, 1 << PIN_POWER) };
}

/// The radio's controller, once [`start_wifi`] has made it.
fn controller() -> Option<&'static WifiController> {
    unsafe { (*core::ptr::addr_of!(WIFI)).as_ref() }
}

/// The radio's controller, mutably, once [`start_wifi`] has made it.
fn controller_mut() -> Option<&'static mut WifiController> {
    unsafe { (*core::ptr::addr_of_mut!(WIFI)).as_mut() }
}

/// Whether [`start_wifi`] made the radio's controller, whatever the radio is doing: off, starting,
/// up or failed. A program's stack is built over it whenever it exists.
pub fn fitted() -> bool {
    controller().is_some()
}

/// The address a program's stack is made with: the chip's own once the radio has read it, else a
/// placeholder the stack replaces with the chip's before it sends a frame.
pub fn mac() -> [u8; 6] {
    controller().and_then(|wifi| wifi.station().address()).unwrap_or(PLACEHOLDER_MAC)
}

/// The chip's own address, once the radio has read it.
pub fn chip_address() -> Option<[u8; 6]> {
    controller().and_then(|wifi| wifi.station().address())
}

/// The radio as a program's network device. Only once [`fitted`]; the firmware runs one program at a
/// time and drops that program's stack before the next is built, so at most one borrow is ever live.
pub fn device() -> &'static mut WifiController {
    unsafe {
        (*core::ptr::addr_of_mut!(WIFI))
            .as_mut()
            .expect("the radio's controller is made by start_wifi before a device is asked for")
    }
}

/// The Wi-Fi seam inside the device a program's stack holds, for its backend to lend.
pub fn view<'a>(device: &'a mut &'static mut WifiController) -> &'a mut dyn WifiControl {
    &mut **device
}
