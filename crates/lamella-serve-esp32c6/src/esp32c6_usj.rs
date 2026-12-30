//! The ESP32-C6's built-in USB Serial/JTAG controller as a byte console for the firmwares in this
//! crate.
//!
//! There is no USB device stack here and none is needed: the peripheral IS a hardware CDC. A byte
//! written to the EP1 data register joins a 64-byte TX packet, and a `WR_DONE` write flushes it to
//! the host, which sees an ordinary serial port. (ESP32-C6 Technical Reference Manual, the USB
//! Serial/JTAG Controller chapter: EP1 data at `0x6000_F000`, the configuration and status word at
//! `0x6000_F004`.)
//!
//! **Every write flushes what it wrote**, which is the difference between this and a UART and the
//! thing a caller gets wrong once. A UART puts each byte on the wire as it goes; here a partial
//! packet simply sits in the FIFO, so a program that prints a line and then computes for a minute
//! would print nothing for a minute -- and a program that ends without a flush would lose its last
//! line entirely, which is the one a reader most wants.
//!
//! Callers include this by `#[path]`; it names nothing of the including binary. The send itself,
//! [`Console`], works through a [`Controller`], so that the console's tests can run it on a model of
//! the controller.

use core::sync::atomic::{AtomicBool, Ordering};

fn write_register(address: usize, value: u32) {
    unsafe { core::ptr::write_volatile(address as *mut u32, value) };
}

fn read_register(address: usize) -> u32 {
    unsafe { core::ptr::read_volatile(address as *const u32) }
}

/// The EP1 data FIFO: the byte to send goes in bits [7:0].
const USJ_EP1: usize = 0x6000_F000;
/// The EP1 configuration/status word.
const USJ_EP1_CONF: usize = 0x6000_F004;
/// Write 1 to flush the pending TX packet to the host.
const WR_DONE: u32 = 1 << 0;
/// 1 = the TX FIFO has room for another byte.
pub const IN_EP_DATA_FREE: u32 = 1 << 1;
/// The TX packet size the peripheral flushes in.
pub const PACKET: usize = 64;

/// What a send needs of the USB Serial/JTAG controller: its configuration and status word, and its
/// TX FIFO. [`Usj`] is the chip's own controller.
pub trait Controller {
    /// Reads the configuration and status word, whose [`IN_EP_DATA_FREE`] bit says whether the TX
    /// FIFO has room for another byte.
    fn status(&mut self) -> u32;
    /// Writes one byte into the TX FIFO.
    fn put(&mut self, byte: u8);
    /// Flushes the TX FIFO's packet to the host (`WR_DONE`).
    fn flush(&mut self);
}

/// The ESP32-C6's own USB Serial/JTAG controller.
pub struct Usj;

impl Controller for Usj {
    fn status(&mut self) -> u32 {
        read_register(USJ_EP1_CONF)
    }

    fn put(&mut self, byte: u8) {
        write_register(USJ_EP1, u32::from(byte));
    }

    fn flush(&mut self) {
        write_register(USJ_EP1_CONF, WR_DONE);
    }
}

/// A send through the controller's TX FIFO: how many reads of the status word a byte may wait for
/// room there, and whether a byte has waited that long since the FIFO last took one.
///
/// The wait for room is BOUNDED, and on this peripheral that is load-bearing rather than cautious:
/// a host that has closed the port never drains the FIFO, so an unbounded spin would wedge the board
/// forever the first time nobody was listening -- including inside a panic handler whose whole job
/// is to say why the board stopped.
///
/// **And once a byte has waited the whole bound, the send stops waiting.** After a flush, the FIFO
/// takes no byte until the host has read the packet (the ESP32-C6 Technical Reference Manual, 32.3.2
/// and Register 32.2), so with no host reading, every byte after the first packet would wait the
/// whole bound, and a program that prints would all but stop. Instead, each later byte goes in if
/// the FIFO has room at the first read of the status word and is dropped if not, until the FIFO takes
/// a byte again. A program that prints then runs at its own pace with nobody reading, and a host that
/// starts reading receives what is sent from then on.
pub struct Console {
    bound: u32,
    /// Whether a byte has waited the whole bound since the FIFO last took one.
    gave_up: AtomicBool,
}

impl Console {
    /// A send in which a byte waits for room for at most `bound` reads of the status word.
    pub const fn new(bound: u32) -> Self {
        Self { bound, gave_up: AtomicBool::new(false) }
    }

    /// One byte into the TX FIFO. Returns whether it went in: a byte that finds no room within the
    /// bound is dropped, and so is one that finds no room at its first read once a byte has waited
    /// the whole bound.
    pub fn byte(&self, controller: &mut impl Controller, byte: u8) -> bool {
        let mut reads = 0u32;
        while controller.status() & IN_EP_DATA_FREE == 0 {
            reads += 1;
            if reads >= self.bound || self.gave_up.load(Ordering::Relaxed) {
                self.gave_up.store(true, Ordering::Relaxed);
                return false;
            }
        }
        self.gave_up.store(false, Ordering::Relaxed);
        controller.put(byte);
        true
    }

    /// A byte stream, flushed one packet at a time.
    ///
    /// The chunking is required rather than tidy: `IN_EP_DATA_FREE` does not clear again until the
    /// packet in hand is flushed, so a stream longer than the FIFO that is written straight through
    /// stalls against its own unflushed packet and is lost past the first 64 bytes.
    pub fn send(&self, controller: &mut impl Controller, bytes: &[u8]) {
        for chunk in bytes.chunks(PACKET) {
            for &byte in chunk {
                self.byte(controller, byte);
            }
            controller.flush();
        }
    }

    /// Waits for the host to read the packet flushed last, and returns whether it has. The wait ends
    /// after the bound, as a byte's wait for room does: a host that has closed the port never reads.
    pub fn drain(&self, controller: &mut impl Controller) -> bool {
        (0..self.bound).any(|_| controller.status() & IN_EP_DATA_FREE != 0)
    }
}

/// How many reads of the status word a wait makes in a millisecond, with the processor at its 160 MHz.
pub const READS_IN_A_MILLISECOND: u32 = 8_000;

/// The console the functions below write through: a byte waits for room for up to 0.3 seconds.
static CONSOLE: Console = Console::new(300 * READS_IN_A_MILLISECOND);

/// One byte into the TX FIFO.
pub fn tx(byte: u8) {
    CONSOLE.byte(&mut Usj, byte);
}

/// A byte stream, flushed one packet at a time.
pub fn send(bytes: &[u8]) {
    CONSOLE.send(&mut Usj, bytes);
}

/// A whole string, allocating NOTHING -- which is what lets a panic handler print its reason when
/// the panic IS an allocation failure. An `alloc::format!` there re-enters the allocator that has
/// just refused.
pub fn str(text: &str) {
    send(text.as_bytes());
}

/// An unsigned decimal, allocation-free, for the same reason as [`str`].
pub fn decimal(mut value: usize) {
    let mut digits = [0u8; 20];
    let mut length = 0;
    loop {
        digits[length] = b'0' + (value % 10) as u8;
        length += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let mut out = [0u8; 20];
    let mut written = 0;
    while length > 0 {
        length -= 1;
        out[written] = digits[length];
        written += 1;
    }
    send(&out[..written]);
}

/// An unsigned 32-bit value as eight hex digits, allocation-free: the form a fault report wants,
/// where a register's bit pattern matters more than its magnitude.
pub fn hex32(mut value: u32) {
    let mut out = [0u8; 8];
    let mut index = 8;
    while index > 0 {
        index -= 1;
        out[index] = b"0123456789abcdef"[(value & 0xf) as usize];
        value >>= 4;
    }
    send(&out);
}
