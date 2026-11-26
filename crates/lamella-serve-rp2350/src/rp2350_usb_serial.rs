//! The board's serial number: the RP2350's 64-bit per-device identifier, read from its OTP, as the
//! 16 uppercase hex digits the USB iSerialNumber gives. Written over a function that reads a
//! register, so a host test can run it over a model of the OTP; `rp2350_usb.rs` supplies the chip's
//! own registers.
//!
//! Facts from the RP2350 datasheet (13.9, OTP): rows 0x000-0x003 are CHIPID0..3, the 64-bit
//! per-device identifier, read ECC-corrected through the `OTP_DATA` alias, where a 32-bit read
//! returns two neighboring 16-bit rows.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, Ordering};

/// The ECC read alias of the OTP: a 32-bit read returns two neighboring 16-bit rows. Rows
/// 0x000-0x003 are CHIPID0..3, the 64-bit per-device identifier.
pub const OTP_DATA_BASE: usize = 0x4013_0000;

/// The chip's 64-bit per-device identifier, from OTP rows CHIPID0..3: the alias's first word is its
/// low half and the next word its high half. `read` reads one 32-bit word at an address.
pub fn device_id(read: &mut impl FnMut(usize) -> u32) -> u64 {
    let low = read(OTP_DATA_BASE);
    let high = read(OTP_DATA_BASE + 4);
    (u64::from(high) << 32) | u64::from(low)
}

/// `id` as 16 uppercase hex digits, the most significant first.
pub fn digits(id: u64) -> [u8; 16] {
    let mut text = [0; 16];
    for (place, digit) in text.iter_mut().enumerate() {
        let nibble = (id >> (60 - 4 * place)) & 0xf;
        *digit = b"0123456789ABCDEF"[nibble as usize];
    }
    text
}

/// The serial-number text, written by the first call to [`Serial::text`] and never again, so every
/// call hands out the same text and no call changes one an earlier call handed out.
pub struct Serial {
    /// [`EMPTY`] until a call takes the write, [`WRITING`] while that call writes `text`, and
    /// [`WRITTEN`] from then on.
    state: AtomicU8,
    text: UnsafeCell<[u8; 16]>,
}

const EMPTY: u8 = 0;
const WRITING: u8 = 1;
const WRITTEN: u8 = 2;

// SAFETY: `text` is written only by the one call whose exchange moves `state` from EMPTY to WRITING,
// and that call stores WRITTEN, with Release, once its write is done. A reference to `text` is made
// only after an Acquire load sees WRITTEN, and nothing writes `text` after that.
unsafe impl Sync for Serial {}

impl Serial {
    /// A serial with no text yet.
    pub const fn new() -> Self {
        Serial { state: AtomicU8::new(EMPTY), text: UnsafeCell::new([0; 16]) }
    }

    /// The text of the identifier `id` returns. The first call asks `id` for it and writes the text;
    /// every call, the first included, returns that text, and no later call asks `id` again. A call
    /// that finds another still writing waits for it, so this is not for an interrupt handler: one
    /// that interrupted the first call's write would wait for it forever.
    pub fn text(&'static self, id: impl FnOnce() -> u64) -> &'static str {
        if self.state.compare_exchange(EMPTY, WRITING, Ordering::Acquire, Ordering::Acquire).is_ok() {
            let digits = digits(id());
            // SAFETY: this call alone moved `state` off EMPTY, so no other call reads or writes `text`,
            // or holds a reference to it, before the store below.
            unsafe { self.text.get().write(digits) };
            self.state.store(WRITTEN, Ordering::Release);
        }
        while self.state.load(Ordering::Acquire) != WRITTEN {
            core::hint::spin_loop();
        }
        // SAFETY: `state` was seen WRITTEN, after which nothing writes `text`, and its bytes are ASCII
        // hex digits.
        unsafe { core::str::from_utf8_unchecked(&*self.text.get()) }
    }
}
