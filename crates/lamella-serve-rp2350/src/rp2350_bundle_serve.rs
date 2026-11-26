//! The serve tier of the firmware that runs a program as a bundle, the Python firmware's and the
//! JavaScript firmware's: the Lamella Link over the board's own USB port, as the C# interpreter
//! firmware has it, so the lamella CLI stores a program in the board's flash, starts it, and follows
//! its output. What runs a bundle is the firmware's runner, `crate::runner`: its language's tier, the
//! one format it loads, and its run.
//!
//! - A HELLO is answered with the runner's tier and format: a bundle stored in the deploy window
//!   (`DEPLOY_BUNDLE`, `DEPLOY_STATUS`, `DEPLOY_CLEAR`), started with or without a reset (`EXEC`),
//!   and stopped (`ABORT`).
//! - A run's output goes to the host as `EVT_OUTPUT` as it is printed, and its end as `EVT_STOPPED`,
//!   with the exit code the runner gives it.
//! - At each boot the board runs the bundle it stores, else, when it stores nothing, the one built
//!   into it, and then serves. A stored bundle that does not read back whole is not run. A run that
//!   took the firmware down is not run again at the next boot: that boot serves.
//! - A stored bundle of another format is not run, at boot or when a host starts it: the board
//!   says why on its console and to the host, as a run that stopped with exit 1.
//! - While a program runs, the board reads its USB when the runner calls [`serve_during_run`], in
//!   the program's own calls. `EXEC_STATUS` is answered that the program runs. A HELLO takes the
//!   board back and an `ABORT` stops the program: either resets the board into its serve loop, so the
//!   board leaves the bus for a moment and the host opens it again.
//! - A runner whose engine can stop a run at its safe points calls [`poll_during_run`] there instead.
//!   A HELLO or an `ABORT` stops the run, and the serve loop answers it once the run has unwound,
//!   with no reset.

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, Ordering};

use lamella_wire::msg::{self, deploy_state, exec_ack, exec_flags, exec_source, output, stop_reason, xfer};
use lamella_wire::{Capabilities, Frame, TargetIdentity, Transport, crc32};

use crate::bundle_window::{HEADER_LEN, Stored};
use crate::rp2350_flash::{IMAGE_LEN, PAGE_BYTES, Rp2350Flash};
use crate::rp2350_flash::settings::SECTOR_BYTES;
use crate::rp2350_usb::UsbBus;
use crate::runner::{self, uart};
use crate::usb_transport::UsbCarrier;

// ---- the link ------------------------------------------------------------------------------------

/// The USB carrier, made once at boot and kept for the board's life: its device holds the
/// enumeration a host has made, and its frame reader the frame that is arriving.
pub(crate) type Link = UsbCarrier<'static, 'static, UsbBus>;

/// A terminal event the carrier has not yet taken: the sequence number it goes out at, and its stop
/// payload, with an exit code (a run's end) or with none (an `ABORT`'s stop).
struct End {
    seq: u16,
    payload: [u8; 14],
    len: usize,
}

impl End {
    /// The event at `seq` whose payload is `stop`, as [`stop`] makes it.
    fn new(seq: u16, stop: &[u8]) -> Self {
        let mut payload = [0u8; 14];
        payload[..stop.len()].copy_from_slice(stop);
        End { seq, payload, len: stop.len() }
    }

    fn payload(&self) -> &[u8] {
        &self.payload[..self.len]
    }
}

/// The carrier and at most one unsent terminal event.
struct LinkState {
    link: Link,
    pending_end: Option<End>,
    /// Whether output was lost after the last chunk that went, so the pending end goes after a chunk
    /// that says so.
    unmarked_loss: bool,
}

/// The chunk that says output was lost, when no chunk after the loss is left to say it: no text, and
/// `OUTPUT_DROPPED`.
const LOSS_MARK: [u8; 2] = [output::STDOUT, output::OUTPUT_DROPPED];

impl LinkState {
    /// Offers the terminal event once, after the chunk that marks lost output when one is owed.
    /// Backpressure and carrier failures leave both queued.
    fn send_pending_end(&mut self) {
        if let Some(end) = &self.pending_end {
            if self.unmarked_loss {
                if self.link.try_send(msg::EVT_OUTPUT, 0, &LOSS_MARK) != Ok(true) {
                    return;
                }
                self.unmarked_loss = false;
            }
            if self.link.try_send(msg::EVT_STOPPED, end.seq, end.payload()) == Ok(true) {
                self.pending_end = None;
            }
        }
    }

    /// Sends any queued terminal event before a reply, retaining it if the carrier fails.
    fn send_reply(&mut self, msg_type: u8, seq: u16, payload: &[u8]) -> Result<(), lamella_wire::TransportError> {
        if let Some(end) = &self.pending_end {
            if self.unmarked_loss {
                self.link.send(msg::EVT_OUTPUT, 0, &LOSS_MARK)?;
                self.unmarked_loss = false;
            }
            self.link.send(msg::EVT_STOPPED, end.seq, end.payload())?;
            self.pending_end = None;
        }
        self.link.send(msg_type, seq, payload)
    }

    /// Drops the queued end, and the mark it owed: a host started a session of its own.
    fn forget_the_last_run(&mut self) {
        self.pending_end = None;
        self.unmarked_loss = false;
    }
}

/// Where the board's one [`Link`] is kept, so the runtime's hooks, which are bare functions, can reach
/// it.
struct LinkCell(UnsafeCell<Option<LinkState>>);

// SAFETY: the RP2350 runs this firmware on one core with no interrupt handler that reaches the link,
// and `with_link_state` refuses a second borrow, so the cell is never reached twice at once.
unsafe impl Sync for LinkCell {}

static LINK: LinkCell = LinkCell(UnsafeCell::new(None));

/// Set while [`with_link_state`] holds the link and its pending event.
static LINK_HELD: AtomicBool = AtomicBool::new(false);

/// Runs `work` on the link, and answers what it answered; `None` when the board has no link (its USB
/// clock did not come up) or the link is already in use further up the stack.
fn with_link<R>(work: impl FnOnce(&mut Link) -> R) -> Option<R> {
    with_link_state(|state| work(&mut state.link))
}

/// Borrows the carrier and its pending event together under the link's reentrancy guard.
fn with_link_state<R>(work: impl FnOnce(&mut LinkState) -> R) -> Option<R> {
    if LINK_HELD.swap(true, Ordering::Acquire) {
        return None;
    }
    // SAFETY: the flag above makes this the only reference to the cell's contents.
    let answer = unsafe { (*LINK.0.get()).as_mut() }.map(work);
    LINK_HELD.store(false, Ordering::Release);
    answer
}

/// Keeps the link the firmware made, for the rest of the board's life.
fn keep_link(link: Link) {
    // SAFETY: called once, at boot, before anything else reaches the cell.
    unsafe { *LINK.0.get() = Some(LinkState { link, pending_end: None, unmarked_loss: false }) };
}

/// The USB device and its vendor interface over the RP2350's controller, built with `build`, which
/// names the board: connected to the bus, which starts the enumeration the link's polls carry on.
pub(crate) fn link_with(
    build: impl FnOnce(&'static usb_device::bus::UsbBusAllocator<UsbBus>) -> (
        crate::usb_transport::WinUsbClass<'static, UsbBus>,
        usb_device::device::UsbDevice<'static, UsbBus>,
    ),
) -> Link {
    let bus: &'static _ = Box::leak(Box::new(UsbBus::new()));
    let (class, device) = build(bus);
    UsbCarrier::new(Box::leak(Box::new(device)), Box::leak(Box::new(class)))
}

/// The next whole frame, servicing the device and retrying its pending terminal event.
/// A possible replacement request leaves the terminal-event decision to its validating handler.
fn next_frame() -> Option<Frame> {
    with_link_state(|state| {
        let frame = state.link.poll().ok().flatten();
        if !frame.as_ref().is_some_and(|frame| matches!(frame.msg_type, msg::HELLO | msg::EXEC)) {
            state.send_pending_end();
        }
        frame
    }).flatten()
}

/// Sends a frame a host is waiting for.
fn reply(msg_type: u8, seq: u16, payload: &[u8]) {
    let _ = with_link_state(|state| state.send_reply(msg_type, seq, payload));
}

/// Answers the `ABORT` at `seq` that stopped the run: its stop event, with no exit code, after the
/// chunk that marks lost output when the run's last output was dropped. Both are the run's end, kept
/// until the carrier takes them, as a run's end is kept.
fn reply_aborted(seq: u16) {
    let end = End::new(seq, &stop(stop_reason::ABORTED, None));
    let lost = OUTPUT_DROPPED.swap(false, Ordering::Relaxed);
    let _ = with_link_state(|state| {
        state.pending_end = Some(end);
        state.unmarked_loss = lost;
        state.send_pending_end();
    });
}

/// Services the device until the run's end has gone, or [`END_REACHES_A_HOST_MS`] pass, then for
/// 50 ms more, so a host that is reading gets the end before a reset takes the board off the bus.
fn send_the_end_before_a_reset() {
    service_for(END_REACHES_A_HOST_MS, || with_link_state(|state| state.pending_end.is_none()).unwrap_or(true));
    drain(50);
}

/// Services the device for `ms` milliseconds, so what was just sent leaves before a reset takes the
/// board off the bus. Frames that arrive meanwhile are dropped: the reset would drop them anyway.
fn drain(ms: u64) {
    service_for(ms, || false);
}

/// The most steps [`for_at_most`] takes while the clock reads the same, so a clock that is not
/// running cannot hold the board in a wait.
const MOST_POLLS: u32 = 1_000_000;

/// Services the device until `done` answers true or `ms` milliseconds pass, dropping frames.
fn service_for(ms: u64, done: impl Fn() -> bool) {
    for_at_most(ms, || {
        if done() {
            return true;
        }
        let _ = next_frame();
        false
    });
}

/// Takes `step` until it answers true or `ms` milliseconds pass. A running clock bounds the wait by
/// time alone: steps are counted only while the clock does not move, and [`MOST_POLLS`] of them end
/// it, so the boot's own tolerance of a clock that does not run cannot hold the board here.
fn for_at_most(ms: u64, mut step: impl FnMut() -> bool) {
    let start = crate::systick_clock::now_ms();
    let (mut last, mut still) = (start, 0u32);
    loop {
        if step() {
            return;
        }
        let now = crate::systick_clock::now_ms();
        if now.saturating_sub(start) >= ms {
            return;
        }
        if now == last {
            still += 1;
            if still >= MOST_POLLS {
                return;
            }
        } else {
            (last, still) = (now, 0);
        }
    }
}

// ---- the boot flag -------------------------------------------------------------------------------

/// Kept across a reset (`.noinit`, which startup does not zero): why the board reset, so the next
/// boot knows whether to run the stored program.
#[unsafe(link_section = ".noinit")]
static mut BOOT_FLAG: u32 = 0;

/// The last run took the firmware down: out of memory, or a fault.
const FAULTED: u32 = 0x5079_4654;
/// A host took the board back from a run.
const TAKEN_BACK: u32 = 0x5079_5442;

/// Resets the processors with `flag` for the next boot to read: SYSRESETREQ keeps `.noinit`, and so
/// [`BOOT_FLAG`]. The board first leaves the USB bus for long enough that the host sees it go
/// (`rp2350_usb::detach_and_reset`): the reset restarts only the processors, and the USB controller
/// would keep its pull-up through it.
fn reset_with(flag: u32) -> ! {
    // SAFETY: a plain store to a static nothing else is using; the reset follows.
    unsafe { core::ptr::write_volatile(&raw mut BOOT_FLAG, flag) };
    runner::before_reset();
    crate::rp2350_usb::detach_and_reset()
}

/// Resets into the serve loop after a fault, so a program that takes the firmware down is not run
/// again at the next boot: that boot serves, and the one after it runs the program again.
pub(crate) fn reset_after_fault() -> ! {
    reset_with(FAULTED)
}

/// Reads and clears the flag the last reset left.
fn take_boot_flag() -> u32 {
    // SAFETY: read and cleared once, at boot, before anything else runs.
    unsafe {
        let flag = core::ptr::read_volatile(&raw const BOOT_FLAG);
        core::ptr::write_volatile(&raw mut BOOT_FLAG, 0);
        flag
    }
}

// ---- the stored bundle ---------------------------------------------------------------------------

/// Where the bundle's bytes begin: the window's second page, so the header's page is written on its
/// own. The header, and how the window is read, are [`crate::bundle_window`]'s.
const BUNDLE_AT: usize = PAGE_BYTES;

/// The largest bundle the window holds.
const BUNDLE_ROOM: usize = IMAGE_LEN - BUNDLE_AT;

/// What the deploy window holds, its bytes read back. A program of this firmware's format whose
/// header declares a length other than the one stored is damaged, not another format's.
fn stored(window: &'static [u8]) -> Stored<'static> {
    let held = crate::bundle_window::stored(window, BUNDLE_AT, |bytes| crc32::update(0, bytes), |bytes| {
        runner::is_bundle_header(bytes, bytes.len())
    });
    match held {
        Stored::OtherFormat(bytes) if runner::opens_this_format(bytes) => Stored::Damaged,
        other => other,
    }
}

/// Every sector of the window that holds anything, erased; answers how many bytes that was, or
/// `None` when an erase failed.
fn clear_window(flash: &mut Rp2350Flash) -> Option<usize> {
    let window = flash.window();
    let sectors = IMAGE_LEN / SECTOR_BYTES;
    let holds = |index: usize| window[index * SECTOR_BYTES..(index + 1) * SECTOR_BYTES].iter().any(|&b| b != 0xFF);
    let (mut erased, mut index) = (0, 0);
    while index < sectors {
        if !holds(index) {
            index += 1;
            continue;
        }
        let first = index;
        while index < sectors && holds(index) {
            index += 1;
        }
        let len = (index - first) * SECTOR_BYTES;
        if !flash.erase_window_range(first * SECTOR_BYTES, len) {
            return None;
        }
        erased += len;
    }
    Some(erased)
}

/// How far a deploy has written, the total its first chunk declared, and the CRC-32 of what it wrote,
/// as the flash reads it back. Nothing is open between transfers.
#[derive(Default)]
struct Deploy {
    frontier: usize,
    total: usize,
    crc: u32,
}

/// One `DEPLOY_BUNDLE` chunk, `[offset u32][total u32][bytes]`, written to the window: answers the
/// transfer status and the CRC-32 of the bundle's bytes up to the end of this chunk, as the flash
/// reads them back.
///
/// The chunk at offset 0 must open a bundle this firmware runs, or nothing is erased: that is the
/// last moment a wrong payload can be refused without the program the board holds being lost. It
/// then ends any transfer it restarts and clears the window, so an erase that fails leaves no
/// transfer open. The chunks follow in order, each where the last ended and declaring the total the
/// first declared, and after the last one the header goes down and the transfer is over, so a board
/// reset part way stores nothing and a chunk after the last is refused.
fn deploy_chunk(flash: &mut Rp2350Flash, deploy: &mut Deploy, payload: &[u8]) -> (u8, u32) {
    let Some(header) = payload.get(..8) else {
        return (xfer::RANGE_REJECTED, 0);
    };
    let offset = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let total = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    let chunk = &payload[8..];
    if total > BUNDLE_ROOM || offset.saturating_add(chunk.len()) > total {
        return (xfer::RANGE_REJECTED, 0);
    }
    if offset == 0 {
        if !runner::is_bundle_header(chunk, total) {
            return (xfer::WRITE_FAILED, 0);
        }
        *deploy = Deploy::default();
        if clear_window(flash).is_none() {
            return (xfer::WRITE_FAILED, 0);
        }
        deploy.total = total;
    } else if total != deploy.total {
        *deploy = Deploy::default();
        return (xfer::RANGE_REJECTED, 0);
    }
    if offset != deploy.frontier || !flash.program_window(BUNDLE_AT + offset, chunk) {
        *deploy = Deploy::default();
        return (xfer::WRITE_FAILED, 0);
    }
    let end = offset + chunk.len();
    deploy.crc = crc32::update(deploy.crc, &flash.window()[BUNDLE_AT + offset..BUNDLE_AT + end]);
    deploy.frontier = end;
    if end == total {
        let mut header = [0u8; HEADER_LEN];
        header[..4].copy_from_slice(&(total as u32).to_le_bytes());
        header[4..].copy_from_slice(&deploy.crc.to_le_bytes());
        let crc = deploy.crc;
        *deploy = Deploy::default();
        if !flash.program_window(0, &header) {
            return (xfer::WRITE_FAILED, 0);
        }
        return (xfer::MATCHED, crc);
    }
    (xfer::MATCHED, deploy.crc)
}

// ---- a run ---------------------------------------------------------------------------------------

/// Who a run's output goes to.
const TO_NOBODY: u8 = 0;
/// The host that started the run, which is reading: each frame waits until the host takes it.
const TO_HOST: u8 = 1;
/// Whoever reads the link: a run the board started at boot, which no host asked for, sends a frame
/// only when the host takes it at once, and drops it otherwise. Its end remains queued until the
/// carrier accepts it or an accepted HELLO or EXEC replaces its session.
const TO_ANYONE: u8 = 2;

static OUTPUT_TO: AtomicU8 = AtomicU8::new(TO_NOBODY);

/// Set when output was dropped, so the next chunk that goes says so.
static OUTPUT_DROPPED: AtomicBool = AtomicBool::new(false);

/// The sequence number a run's end goes out at: the `EXEC` that started it, or 0 for a boot run.
static RUN_SEQ: AtomicU16 = AtomicU16::new(0);

/// The most text one `EVT_OUTPUT` frame carries.
const OUTPUT_CHUNK: usize = 1024;

/// Runs `body` with the serve tier's own heap: what the serve tier allocates while a program runs --
/// a frame read, a frame sent -- is the serve tier's to keep, not the run's, whose heap is made whole
/// when the run is over.
fn in_the_serve_tiers_heap<T>(body: impl FnOnce() -> T) -> T {
    let in_run = crate::run_heap::to_serve();
    let answer = body();
    crate::run_heap::resume(in_run);
    answer
}

/// Sends `text` on `stream` to whoever [`OUTPUT_TO`] names: a run's output, which its runner hands
/// here as the program prints it.
pub(crate) fn send_output(stream: u8, text: &str) {
    send_output_pieces(stream, &[text]);
}

/// Sends `pieces`, one after another, as [`send_output`] sends the one text they make, with no copy of
/// that text: each frame is made from the pieces where the text would be cut, so the host receives
/// the same frames. A line a program prints goes so with its ending, and asks the serve tier for no
/// more than a frame, however long the line.
pub(crate) fn send_output_pieces(stream: u8, pieces: &[&str]) {
    in_the_serve_tiers_heap(|| send_output_now(stream, pieces));
}

/// How long the next frame's text is when `pieces`, read as one text from piece `piece` at byte `at`,
/// is cut as `lamella_runner::debug::output_chunks` cuts a text: at most [`OUTPUT_CHUNK`] bytes, never
/// within a character. Answers that length, and where the frame after it begins.
fn next_frame_text(pieces: &[&str], (mut piece, mut at): (usize, usize)) -> (usize, (usize, usize)) {
    let mut len = 0;
    while let Some(text) = pieces.get(piece) {
        let rest = &text[at..];
        let room = OUTPUT_CHUNK - len;
        if rest.len() <= room {
            len += rest.len();
            (piece, at) = (piece + 1, 0);
            continue;
        }
        let mut take = room;
        while take > 0 && !rest.is_char_boundary(take) {
            take -= 1;
        }
        len += take;
        at += take;
        break;
    }
    (len, (piece, at))
}

/// [`send_output_pieces`], in whichever heap is current.
fn send_output_now(stream: u8, pieces: &[&str]) {
    let mut from = (0, 0);
    loop {
        let (len, next) = next_frame_text(pieces, from);
        if len == 0 {
            return;
        }
        let mut payload = Vec::with_capacity(2 + len);
        payload.extend_from_slice(&[stream, 0]);
        let (mut piece, mut at) = from;
        while payload.len() < 2 + len {
            let rest = &pieces[piece].as_bytes()[at..];
            let take = rest.len().min(2 + len - payload.len());
            payload.extend_from_slice(&rest[..take]);
            (piece, at) = if take == rest.len() { (piece + 1, 0) } else { (piece, at + take) };
        }
        from = next;
        let flags = if payload.last() == Some(&b'\n') { output::ENDS_ON_LINE_BOUNDARY } else { 0 };
        let dropped = if OUTPUT_DROPPED.load(Ordering::Relaxed) { output::OUTPUT_DROPPED } else { 0 };
        payload[1] = flags | dropped;
        let sent = match OUTPUT_TO.load(Ordering::Relaxed) {
            TO_HOST => {
                let sent = with_link(|link| link.send(msg::EVT_OUTPUT, 0, &payload).is_ok()) == Some(true);
                if !sent {
                    OUTPUT_TO.store(TO_ANYONE, Ordering::Relaxed);
                }
                sent
            }
            TO_ANYONE => with_link(|link| link.try_send(msg::EVT_OUTPUT, 0, &payload) == Ok(true)) == Some(true),
            _ => false,
        };
        OUTPUT_DROPPED.store(!sent, Ordering::Relaxed);
    }
}

/// When the link was last read during a run: the low 32 bits of the clock's milliseconds, which is
/// all a once-a-millisecond limit compares.
static LAST_SERVED_MS: AtomicU32 = AtomicU32::new(0);

/// Reads the link during a run: `EXEC_STATUS` is answered that the program runs, a HELLO takes the
/// board back and an `ABORT` stops the program, each by a reset into the serve loop. Anything else
/// is dropped: a host asks one thing of a running board at a time, and these are what it asks. A
/// runner calls it in the program's own calls.
pub(crate) fn serve_during_run() {
    in_the_serve_tiers_heap(serve_during_run_now);
}

/// [`serve_during_run`], in whichever heap is current.
fn serve_during_run_now() {
    LAST_SERVED_MS.store(crate::systick_clock::now_ms() as u32, Ordering::Relaxed);
    let Some(frame) = next_frame() else {
        return;
    };
    match frame.msg_type {
        msg::EXEC_STATUS => reply(msg::EXEC_ACK, frame.seq, &[exec_ack::RUNNING]),
        msg::HELLO if refused_during_a_run(&frame) => {}
        msg::HELLO => reset_with(TAKEN_BACK),
        msg::ABORT => {
            reply_aborted(frame.seq);
            send_the_end_before_a_reset();
            reset_with(TAKEN_BACK)
        }
        _ => {}
    }
}

/// A request a run's poll heard that stops the run: a HELLO, which takes the board back, or an
/// `ABORT`, which ends the program. The serve loop answers it once the run has unwound.
struct HeardCell(UnsafeCell<Option<Frame>>);

// SAFETY: as [`LinkCell`]'s: one core, no interrupt handler that reaches it, and each access is a
// whole take or a whole store from the one thread that runs the serve loop and the run.
unsafe impl Sync for HeardCell {}

static HEARD: HeardCell = HeardCell(UnsafeCell::new(None));

/// Keeps `frame` for the serve loop to answer.
fn keep_heard(frame: Frame) {
    // SAFETY: see [`HeardCell`].
    unsafe { *HEARD.0.get() = Some(frame) };
}

/// The frame a run's poll kept, if it kept one.
fn take_heard() -> Option<Frame> {
    // SAFETY: see [`HeardCell`].
    unsafe { (*HEARD.0.get()).take() }
}

/// Polls since the link was last read during a run.
static POLLS_SINCE_SERVED: AtomicU32 = AtomicU32::new(0);

/// How many polls read the link once when the clock does not move between them, so a board whose
/// clock does not run is still answered.
const POLLS_WITHOUT_A_CLOCK: u32 = 10_000;

/// The poll a runner gives an engine that can stop a run at its safe points (every call and every
/// loop iteration): it reads the link at most once a millisecond. `EXEC_STATUS` is answered that the
/// program runs. A HELLO or an `ABORT` is kept for the serve loop, and the answer is `true`, so the
/// engine stops the run; anything else is dropped, as [`serve_during_run`] drops it.
#[allow(dead_code)]
pub(crate) fn poll_during_run() -> bool {
    in_the_serve_tiers_heap(poll_during_run_now)
}

/// [`poll_during_run`], in whichever heap is current.
#[allow(dead_code)]
fn poll_during_run_now() -> bool {
    let now = crate::systick_clock::now_ms() as u32;
    let polls = POLLS_SINCE_SERVED.fetch_add(1, Ordering::Relaxed) + 1;
    if now == LAST_SERVED_MS.load(Ordering::Relaxed) && polls < POLLS_WITHOUT_A_CLOCK {
        return false;
    }
    LAST_SERVED_MS.store(now, Ordering::Relaxed);
    POLLS_SINCE_SERVED.store(0, Ordering::Relaxed);
    let Some(frame) = next_frame() else {
        return false;
    };
    match frame.msg_type {
        msg::EXEC_STATUS => {
            reply(msg::EXEC_ACK, frame.seq, &[exec_ack::RUNNING]);
            false
        }
        msg::HELLO if refused_during_a_run(&frame) => false,
        msg::HELLO | msg::ABORT => {
            keep_heard(frame);
            true
        }
        _ => false,
    }
}

/// Reads the link during a run at most once a millisecond, `now_ms` being the clock's reading: for a
/// runner whose program polls something in a tight loop and reads the clock in each pass.
#[allow(dead_code)]
pub(crate) fn serve_once_a_millisecond(now_ms: u64) {
    if now_ms as u32 != LAST_SERVED_MS.load(Ordering::Relaxed) {
        serve_during_run();
    }
}

/// The protocol versions this tier speaks.
const RANGE: lamella_wire::ProtocolRange =
    lamella_wire::ProtocolRange { min: lamella_wire::PROTOCOL_VERSION, max: lamella_wire::PROTOCOL_VERSION };

/// Answers a HELLO heard during a run that the board would refuse as the serve loop answers it --
/// dropped when it does not decode, refused when it shares no protocol version with this tier -- and
/// says whether it was one. A refused HELLO leaves the run as it was: only one the board accepts takes
/// the board back.
fn refused_during_a_run(frame: &Frame) -> bool {
    match lamella_wire::Hello::decode(&frame.payload) {
        None => true,
        Some(hello) if lamella_wire::negotiate(hello.range, RANGE).is_none() => {
            reply(msg::HELLO_NAK, frame.seq, &lamella_wire::HelloNak { target_range: RANGE }.encode());
            true
        }
        Some(_) => false,
    }
}

/// A stop event's payload: the reason, no stop site, and the exit code when the run has one.
fn stop(reason: u8, exit: Option<i32>) -> Vec<u8> {
    let mut payload = Vec::with_capacity(14);
    payload.push(reason);
    payload.extend_from_slice(&[0; 8]);
    if let Some(exit) = exit {
        payload.extend_from_slice(&exit.to_le_bytes());
        payload.push(0);
    }
    payload
}

/// Queues a run's end without waiting for a reader. The serve loop retries it on each poll.
fn send_end(reason: u8, exit: i32) {
    let end = End::new(RUN_SEQ.load(Ordering::Relaxed), &stop(reason, Some(exit)));
    let lost = OUTPUT_DROPPED.load(Ordering::Relaxed);
    let _ = with_link_state(|state| {
        if state.pending_end.is_none() {
            state.pending_end = Some(end);
            state.unmarked_loss = lost;
        }
        state.send_pending_end();
    });
}

/// The refusal a stored bundle of another format gets, at boot and when a host starts it: the
/// board's answer every firmware gives, from the one place the answers are spelled.
const OTHER_FORMAT: &str = lamella_wire::image_format::REDEPLOY_PROGRAM;

/// Set by a runner whose run left the board unable to start the next run as the first one started:
/// the board resets, into serving, once the run's end is sent.
static RESET_ONCE_ENDED: AtomicBool = AtomicBool::new(false);

/// Asks for a reset into serving once the run's end is sent: the runner's fallback when it cannot
/// make its run's heap whole again.
pub(crate) fn reset_once_the_run_has_ended() {
    RESET_ONCE_ENDED.store(true, Ordering::Relaxed);
}

/// Runs `bundle` with the firmware's runner, sending its output and its end as [`OUTPUT_TO`] says,
/// at `seq`.
fn run(bundle: &'static [u8], to: u8, seq: u16, setup: &runner::Setup) {
    OUTPUT_TO.store(to, Ordering::Relaxed);
    OUTPUT_DROPPED.store(false, Ordering::Relaxed);
    RUN_SEQ.store(seq, Ordering::Relaxed);
    let (reason, exit) = if runner::is_bundle_header(bundle, bundle.len()) {
        runner::run(bundle, setup)
    } else {
        uart::str(runner::PREFIX);
        uart::str(OTHER_FORMAT);
        uart::str("\r\n");
        send_output(output::STDERR, &alloc::format!("{OTHER_FORMAT}\n"));
        (stop_reason::TRAP, 1)
    };
    match take_heard() {
        Some(frame) if frame.msg_type == msg::ABORT => reply_aborted(frame.seq),
        Some(frame) => keep_heard(frame),
        None => send_end(reason, exit),
    }
    OUTPUT_TO.store(TO_NOBODY, Ordering::Relaxed);
    if RESET_ONCE_ENDED.swap(false, Ordering::Relaxed) && with_link(|_| ()).is_some() {
        send_the_end_before_a_reset();
        reset_with(TAKEN_BACK);
    }
}

/// How long the reset fallback waits for a run's end to reach a host before the board resets: a host
/// that follows the run reads it at once.
const END_REACHES_A_HOST_MS: u64 = 2000;

// ---- the serve loop ------------------------------------------------------------------------------

/// What this tier does, and nothing it does not.
fn capabilities(clock: bool) -> Capabilities {
    let mut caps = Capabilities::BUNDLE
        | Capabilities::DEPLOY_PREFIX_CRC
        | Capabilities::EXEC_NO_RESET
        | Capabilities::PROFILE_CHIPID;
    if clock {
        caps |= Capabilities::MONOTONIC_CLOCK;
    }
    Capabilities(caps)
}

/// Answers a HELLO with this board's identity and this tier's capabilities, and says whether it was
/// accepted, which starts a session of the host's own.
fn hello(frame: &Frame, caps: Capabilities, identity: &TargetIdentity) -> bool {
    use lamella_wire::{Hello, target_respond};
    with_link_state(|state| {
        let inbound = state.link.max_inbound_payload();
        match Hello::decode(&frame.payload) {
            Some(hello) => match target_respond(&hello, RANGE, caps, identity.clone(), inbound, Some(&runner::FORMATS)) {
                Ok(ack) => {
                    state.forget_the_last_run();
                    let _ = state.send_reply(msg::HELLO_ACK, frame.seq, &ack.encode());
                    true
                }
                Err(nak) => {
                    let _ = state.send_reply(msg::HELLO_NAK, frame.seq, &nak.encode());
                    false
                }
            },
            None => false,
        }
    })
    .unwrap_or(false)
}

/// The answer to `DEPLOY_STATUS`: `state(u8) | tier(u8) | checksum(u64) | window(u32)`. The checksum
/// is the stored bundle's CRC-32, verified against its bytes, which is what a host compares with
/// the CRC-32 of the bundle it would send.
fn deploy_status(flash: &Rp2350Flash) -> [u8; 14] {
    let (state, tier, checksum) = match stored(flash.window()) {
        Stored::Nothing => (deploy_state::NONE, 0, 0),
        Stored::Bundle(_, crc) => (deploy_state::VERIFIED, runner::TIER, u64::from(crc)),
        Stored::OtherFormat(_) | Stored::Damaged => (deploy_state::UNVERIFIABLE, 0, 0),
        Stored::OtherRuntime => (deploy_state::TIER_MISMATCH, msg::tier::CIL, 0),
    };
    let mut payload = [0u8; 14];
    payload[0] = state;
    payload[1] = tier;
    payload[2..10].copy_from_slice(&checksum.to_le_bytes());
    payload[10..].copy_from_slice(&(BUNDLE_ROOM as u32).to_le_bytes());
    payload
}

/// Serves the link until a request resets the board.
fn serve(flash: &mut Rp2350Flash, setup: &runner::Setup, caps: Capabilities, identity: &TargetIdentity) -> ! {
    let mut deploy = Deploy::default();
    loop {
        let Some(frame) = take_heard().or_else(next_frame) else {
            continue;
        };
        let seq = frame.seq;
        match frame.msg_type {
            msg::HELLO => {
                if hello(&frame, caps, identity) {
                    deploy = Deploy::default();
                }
            }
            msg::ABORT | msg::EXEC_STATUS => reply(msg::EXEC_ACK, seq, &[exec_ack::IDLE]),
            msg::DEPLOY_STATUS => reply(msg::DEPLOY_STATUS_RESULT, seq, &deploy_status(flash)),
            msg::DEPLOY_BUNDLE => {
                let (status, crc) = deploy_chunk(flash, &mut deploy, &frame.payload);
                let mut payload = [status, 0, 0, 0, 0];
                payload[1..].copy_from_slice(&crc.to_le_bytes());
                reply(msg::XFER_RESULT, seq, &payload);
            }
            msg::DEPLOY_CLEAR => {
                deploy = Deploy::default();
                let (status, erased) = match clear_window(flash) {
                    Some(bytes) => (xfer::MATCHED, bytes as u32),
                    None => (xfer::WRITE_FAILED, 0),
                };
                let mut payload = [status, 0, 0, 0, 0];
                payload[1..].copy_from_slice(&erased.to_le_bytes());
                reply(msg::XFER_RESULT, seq, &payload);
            }
            msg::EXEC => {
                let source = frame.payload.first().copied().unwrap_or(0);
                let flags = frame.payload.get(1).copied().unwrap_or(0);
                let bundle = match stored(flash.window()) {
                    Stored::Bundle(bytes, _) | Stored::OtherFormat(bytes) => Some(bytes),
                    _ => None,
                };
                if source != exec_source::DEPLOYED {
                    reply(msg::EXEC_ACK, seq, &[exec_ack::NO_SUCH_SOURCE]);
                } else if flags & exec_flags::START_HALTED != 0 {
                    reply(msg::EXEC_ACK, seq, &[exec_ack::HALTED_UNSUPPORTED]);
                } else if let Some(bundle) = bundle {
                    let _ = with_link_state(LinkState::forget_the_last_run);
                    reply(msg::EXEC_ACK, seq, &[exec_ack::STARTED]);
                    if flags & exec_flags::NO_RESET != 0 {
                        run(bundle, TO_HOST, seq, setup);
                    } else {
                        drain(50);
                        reset_with(0);
                    }
                } else {
                    reply(msg::EXEC_ACK, seq, &[exec_ack::NOTHING_TO_RUN]);
                }
            }
            other => reply(msg::ERROR, seq, &lamella_wire::error::unknown_message_type(other)),
        }
    }
}

/// How long a boot that is about to run a program services the USB first, so a host that is
/// attached finishes enumerating the board: the program reads the link only when it prints, sleeps
/// or waits.
const ENUMERATION_MS: u64 = 2000;

/// What the firmware hands its serve tier at boot.
pub(crate) struct Boot {
    /// The board's link, or `None` when its USB clock did not come up.
    pub(crate) link: Option<Link>,
    /// What this board's HELLO says it is.
    pub(crate) identity: TargetIdentity,
    /// What the runner's runs need from the boot.
    pub(crate) setup: runner::Setup,
    /// Whether the installed clock was seen moving.
    pub(crate) clock_runs: bool,
    /// The bundle built into the image: a program, or a placeholder that opens no bundle.
    pub(crate) built_in: &'static [u8],
}

/// The boot: the link, then the stored program, else the one built in, then the serve loop. A board
/// whose USB has no clock has no link: it runs what a boot with one runs, and then stays as its
/// program left it.
pub(crate) fn boot(boot: Boot) -> ! {
    let Boot { link, identity, setup, clock_runs, built_in } = boot;
    let flag = take_boot_flag();
    let mut flash = Rp2350Flash::new();
    let linked = link.is_some();
    match link {
        Some(link) => keep_link(link),
        None => console_line("no USB clock, so no link"),
    }
    if let Some(bundle) = boot_program(flag, linked, flash.window(), built_in) {
        let to = if linked {
            service_for(ENUMERATION_MS, || with_link(|link| link.is_configured()).unwrap_or(false));
            TO_ANYONE
        } else {
            TO_NOBODY
        };
        console_line("running the program");
        run(bundle, to, 0, &setup);
    }
    if !linked {
        loop {}
    }
    console_line("serving");
    serve(&mut flash, &setup, capabilities(clock_runs), &identity)
}

/// What a boot runs, from the flag the last reset left, whether the board has a link, the deploy
/// `window` and the bundle `built_in` to the image; `None` when it runs nothing and serves. The
/// built-in program runs only when the window holds nothing: a stored program that does not read
/// back whole, or another runtime's, is said on the console and not run, and the status a host reads
/// says the same.
fn boot_program(flag: u32, linked: bool, window: &'static [u8], built_in: &'static [u8]) -> Option<&'static [u8]> {
    match flag {
        FAULTED if linked => {
            console_line("the last run took the firmware down; serving instead of running it");
            None
        }
        FAULTED => {
            console_line("the last run took the firmware down; not running it again");
            None
        }
        TAKEN_BACK if linked => None,
        _ => match stored(window) {
            Stored::Bundle(bundle, _) | Stored::OtherFormat(bundle) => Some(bundle),
            Stored::Nothing => runner::is_bundle_header(built_in, built_in.len()).then_some(built_in),
            Stored::Damaged => {
                console_line("the stored program does not read back whole, so it is not run");
                None
            }
            Stored::OtherRuntime => {
                console_line("the stored program is a C# program, so it is not run");
                None
            }
        },
    }
}

/// Says `text` on the board's console as a line of this firmware's, after the runner's prefix.
fn console_line(text: &str) {
    uart::str(runner::PREFIX);
    uart::str(text);
    uart::str("\r\n");
}

