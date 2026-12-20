//! Networking + TLS runtime support for the AOT tier: `#[no_mangle]` C-ABI entry points
//! over the SAME `NetBackend`/`TlsBackend` traits the interpreter binds -- one native
//! stack (smoltcp, with mbedTLS or rustls), two thin consumers, so "runs on interpreter-P => runs on
//! device-P" holds for sockets and TLS by construction.

#![no_std]
#![allow(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;

use lamella_cil_runtime::net::timeout::Timeouts;
use lamella_cil_runtime::net::{Interest, NetBackend, NetResult};

#[cfg(feature = "tls-rustls")]
mod engine_stack;
#[cfg(feature = "tls-rustls")]
mod records;
#[cfg(feature = "tls-rustls")]
mod rustls_engine;
#[cfg(feature = "tls-test-server")]
mod test_server;
#[cfg(feature = "tls-entry-points")]
mod tls;

/// The managed poll loops' sentinels (Socket.cs): retry, and hard failure.
const WOULD_BLOCK: i32 = -1;
const SOCK_ERROR: i32 = -2;


/// The word holding the caller-provided region base (0 before init): a zero-initialized static, on
/// the device as on the host.
///
/// It is not a fixed RAM address because a fixed address has to be owned, and this one was not: it
/// was `0x2000_0104`, the word that holds the collector's heap end. Initializing networking moved the
/// heap's end to the net region's base, so the collector sized a heap that did not exist and carved
/// its mark bitmap out of unmapped memory. A static is placed by the linker in the archive's `.bss`
/// run, which every image's startup clears, so it reads 0 until init with nobody else's word in reach.
#[inline]
fn rt_base_slot() -> *mut usize {
    static mut RT_BASE: usize = 0;
    core::ptr::addr_of_mut!(RT_BASE)
}

const TICKS_OFF: usize = 0;
const STATE_OFF: usize = 8;

/// Where the region keeps the TLS engine's cells: after the network's.
#[cfg(feature = "tls-entry-points")]
const TLS_OFF: usize =
    (STATE_OFF + core::mem::size_of::<NetRtState>()).next_multiple_of(core::mem::align_of::<tls::TlsCells>());
#[cfg(feature = "tls-entry-points")]
const CELLS_END: usize = TLS_OFF + core::mem::size_of::<tls::TlsCells>();
#[cfg(not(feature = "tls-entry-points"))]
const CELLS_END: usize = STATE_OFF + core::mem::size_of::<NetRtState>();

/// Where the region keeps the bookkeeping of its heap: after the cells.
const HEAP_OFF: usize = CELLS_END.next_multiple_of(core::mem::align_of::<lamella_heap::LockedHeap>());

/// The net/TLS heap: the rest of the caller region, handed out through [`rt_alloc`] and taken back
/// through [`rt_dealloc`]. A freed block returns to its size class's free list and the next request of
/// that class reuses it, so a program that opens and closes connections or TLS sessions runs in the
/// same memory however long it runs.
///
/// `None` until [`lamella_net_rt_init_ram`] has made it, in the region, with its bookkeeping.
fn net_heap() -> Option<&'static lamella_heap::LockedHeap> {
    let base = rt_base();
    if base == 0 {
        return None;
    }
    Some(unsafe { &*((base + HEAP_OFF) as *const lamella_heap::LockedHeap) })
}

/// The network's mutable cells, placed in the caller region at `base + STATE_OFF`.
#[repr(C)]
struct NetRtState {
    net: Option<Box<dyn NetBackend>>,
    /// The SAME monotonic millisecond clock the net stack was constructed with -- copied here so
    /// `lamella_net_now_ms` exposes it to the AOT scheduler's reactor without a board-specific
    /// symbol (single source of truth: the reactor's `now_millis` and `NetSmoltcp`'s `now_ms`
    /// read one timer). It lives in the caller-provided region with the backend cells.
    now_ms: Option<fn() -> u64>,
    /// How long a receive on each socket waits: the table every language runtime of a board keeps.
    timeouts: Timeouts,
}

/// The caller region base, or 0 before [`lamella_net_rt_init_ram`].
#[inline]
fn rt_base() -> usize {
    unsafe { *rt_base_slot() }
}

/// The network's cells in the caller region, or `None` before init. The reference covers
/// ONLY the [`NetRtState`] (not the allocator's cursor/end/ticks words, and not the TLS engine's
/// cells), so allocating or ticking the clock while it is held stays disjoint.
fn rt_state() -> Option<&'static mut NetRtState> {
    let base = rt_base();
    if base == 0 {
        return None;
    }
    Some(unsafe { &mut *((base + STATE_OFF) as *mut NetRtState) })
}

/// The TLS engine's cells in the caller region, or `None` before init. A pointer and no reference, because the engine's calls
/// borrow one cell while they read another.
#[cfg(feature = "tls-entry-points")]
fn tls_cells() -> Option<*mut tls::TlsCells> {
    let base = rt_base();
    (base != 0).then_some((base + TLS_OFF) as *mut tls::TlsCells)
}

/// Allocates `layout` from the net/TLS heap, or returns null before init or when the heap cannot
/// serve it (the global allocator's out-of-memory signal). The heap's bookkeeping lies beside the
/// [`NetRtState`] cells and not in them, so this is safe to call (e.g. from a `net.connect()` that
/// allocates) while one of them is borrowed.
pub fn rt_alloc(layout: core::alloc::Layout) -> *mut u8 {
    #[cfg(feature = "tls-test-server")]
    if let Some(memory) = test_server::memory_at_work() {
        return memory.allocate(layout);
    }
    let Some(heap) = net_heap() else { return core::ptr::null_mut() };
    unsafe { core::alloc::GlobalAlloc::alloc(heap, layout) }
}

/// Takes back a block [`rt_alloc`] handed out, for the next request of its size to reuse, or a block of the TLS records'
/// memory, which goes back there. In an archive with the rustls engine each block is wiped first, because a session's keys
/// and what it decrypted lie in such blocks.
///
/// # Safety
/// `pointer` must have come from [`rt_alloc`] with this same `layout`, or be such a vector's, and must not have been
/// taken back already.
pub unsafe fn rt_dealloc(pointer: *mut u8, layout: core::alloc::Layout) {
    #[cfg(feature = "tls-rustls")]
    {
        unsafe { records::wipe(pointer, layout.size()) };
        let records = tls_cells().and_then(|cells| unsafe { (*core::ptr::addr_of!((*cells).records)).as_ref() });
        if let Some(records) = records.filter(|records| records.owns(pointer)) {
            unsafe { records.take_back(pointer, layout) };
            return;
        }
        #[cfg(feature = "tls-test-server")]
        if let Some(memory) = test_server::memory().filter(|memory| memory.owns(pointer)) {
            unsafe { memory.take_back(pointer, layout) };
            return;
        }
    }
    let Some(heap) = net_heap() else { return };
    unsafe { core::alloc::GlobalAlloc::dealloc(heap, pointer, layout) }
}

/// Install the net/TLS runtime state over a caller-provided RAM region `[base, base+len)`. The
/// AOT image's boot calls this ONCE before any net/TLS entry -- the archive has no writable-data
/// segment of its own, so the host hands it a RAM block here. `base` must be 8-aligned and the
/// region unused by anything else for the program's lifetime.
///
/// # Safety
/// `base` must point to `len` writable bytes that outlive every net/TLS call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_rt_init_ram(base: *mut u8, len: usize) {
    let base = base as usize;
    unsafe {
        core::ptr::write(
            (base + STATE_OFF) as *mut NetRtState,
            NetRtState { net: None, now_ms: None, timeouts: Timeouts::new() },
        );
        #[cfg(feature = "tls-entry-points")]
        core::ptr::write((base + TLS_OFF) as *mut tls::TlsCells, tls::TlsCells::empty());
        *((base + TICKS_OFF) as *mut u64) = 0;
        let heap = (base + HEAP_OFF) as *mut lamella_heap::LockedHeap;
        core::ptr::write(heap, lamella_heap::LockedHeap::empty());
        let heap_start = (base + HEAP_OFF + core::mem::size_of::<lamella_heap::LockedHeap>() + 15) & !15;
        (*heap).init(heap_start as *mut u8, (base + len).saturating_sub(heap_start));
        *rt_base_slot() = base;
    }
}

/// The network stack as the scheduler of a compiled program calls it. [`REACTOR`] is the one there is.
///
/// The scheduler is in nearly every image, because it is what a thread waits and sleeps in, and most programs use no
/// network. So an image that starts its own network reaches it through a pointer to this, which the start sets, and an image
/// that starts none holds no part of the stack.
pub struct Reactor {
    /// Waits until a socket that a blocked call registered is ready, and drives the stack meanwhile. It waits no longer than
    /// the number of milliseconds it is given, or without an end for [`u64::MAX`]. It writes the ready sockets into the slice
    /// and answers how many. A socket that has no room in the slice is reported again by the next call.
    pub wait: fn(u64, &mut [u32]) -> usize,
    /// Forgets a socket whose thread has woken ([`lamella_net_deregister`]).
    pub deregister: extern "C" fn(i32),
    /// Reads the stack's clock ([`lamella_net_now_ms`]).
    pub now_ms: extern "C" fn() -> u64,
}

/// This crate's stack, for the scheduler. Before the stack has its memory and its backend, no socket is ready and the clock
/// reads 0.
pub static REACTOR: Reactor =
    Reactor { wait: wait_for_sockets, deregister: lamella_net_deregister, now_ms: lamella_net_now_ms };

/// [`Reactor::wait`], over [`lamella_net_poll`]. With no stack installed it answers at once that no socket is ready.
fn wait_for_sockets(timeout_ms: u64, ready: &mut [u32]) -> usize {
    let timeout_ms = i64::try_from(timeout_ms).unwrap_or(-1);
    let count = unsafe { lamella_net_poll(timeout_ms, ready.as_mut_ptr(), ready.len() as u32) };
    count.max(0) as usize
}

#[cfg(feature = "own-network")]
unsafe extern "C" {
    /// Starts the image's network in the `length` bytes at `memory`, runs `program`, ends the network, and answers what
    /// `program` answered. The runtime-support archive defines it. The image's startup enters the program through it when
    /// the link kept it, and hands it the memory that the image then has for its network.
    fn lamella_run_with_network(program: extern "C" fn() -> i32, memory: *mut u8, length: usize) -> i32;

    /// [`lamella_run_with_network`], with the image's TLS engine beside its network. The image's startup enters the program
    /// through this one when the link kept it.
    #[cfg(feature = "tls-rustls")]
    fn lamella_run_with_tls(program: extern "C" fn() -> i32, memory: *mut u8, length: usize) -> i32;
}

/// [`with_net`], for a call that opens the network: a connection, a listener, a datagram socket or a name lookup. A program
/// that uses the network makes one of these before anything else, so this is where an image says that it needs its network
/// started. The reference below keeps [`lamella_run_with_network`] in the link, and the image then has the stack and the
/// memory for it. The image of a program that makes none of these calls has neither.
fn with_opened_net<T>(error: T, operation: impl FnOnce(&mut dyn NetBackend) -> T) -> T {
    #[cfg(feature = "own-network")]
    core::hint::black_box(
        lamella_run_with_network as unsafe extern "C" fn(extern "C" fn() -> i32, *mut u8, usize) -> i32,
    );
    with_net(error, operation)
}

/// Installs the networking backend the C-ABI entries drive. The board firmware calls this once
/// at boot (after [`lamella_net_rt_init_ram`]) with its `SmoltcpNet<BoardDevice>`; a second call
/// replaces the first (dropping any open sockets with the old backend). A board should ALSO call
/// [`set_now_ms`] with the SAME clock it handed the backend, so [`lamella_net_now_ms`] can expose it.
pub fn install_net(backend: Box<dyn NetBackend>) {
    if let Some(state) = rt_state() {
        state.net = Some(backend);
    }
}

/// Takes the networking backend out again, with every socket that is still open, once the program has ended. Every call that
/// comes after it reports the error sentinel.
pub fn remove_net() {
    if let Some(state) = rt_state() {
        state.net = None;
    }
}

/// Records the monotonic millisecond clock the net stack runs on, so the AOT scheduler's reactor
/// reads the SAME timer through [`lamella_net_now_ms`] rather than hard-coding a board's timer. The
/// board firmware calls this with the same `now_ms` it passed `SmoltcpNet::new`; [`install_loopback`]
/// registers its counting clock here for the QEMU vehicle.
pub fn set_now_ms(now_ms: fn() -> u64) {
    if let Some(state) = rt_state() {
        state.now_ms = Some(now_ms);
    }
}

/// Installs a smoltcp LOOPBACK stack at 127.0.0.1/8 -- no MAC, no board: the QEMU / e2e
/// vehicle. `now_ms` is the image's monotonic millisecond clock (QEMU images derive one
/// from a counter loop; boards use their timer). This Rust entry serves the SCHEDULER-LESS
/// tier (serve/interp hosts), whose managed poll loop busy-retries -- so it installs with
/// the 50 ms in-op grace, the only window that tier gives the stack to progress inside
/// each retry.
pub fn install_loopback(now_ms: fn() -> u64) {
    install_loopback_with_grace(now_ms, 50);
}

/// The tier-split core of [`install_loopback`]: the caller states the would-block grace its
/// execution tier needs. The grace exists for scheduler-less callers only; a tier whose
/// socket seams PARK a would-block into the reactor's real wait does the same drive work
/// there, so any in-op grace is pure added latency per op -- it passes 0.
fn install_loopback_with_grace(now_ms: fn() -> u64, would_block_grace_ms: u64) {
    let device = smoltcp::phy::Loopback::new(smoltcp::phy::Medium::Ethernet);
    let mut config = lamella_net_smoltcp::NetConfig::new(
        [0x02, 0, 0, 0, 0, 0x01],
        lamella_net_smoltcp::IpSetup::Static {
            addr: [127, 0, 0, 1],
            prefix_len: 8,
            gateway: None,
            dns: alloc::vec::Vec::new(),
        },
    );
    (config.tcp_rx_buffer, config.tcp_tx_buffer, config.listen_backlog) = (2048, 2048, 1);
    config.would_block_grace_ms = would_block_grace_ms;
    install_net(Box::new(lamella_net_smoltcp::SmoltcpNet::new(
        device, config, now_ms, 0x6c61_6d65_6c6c_6100,
    )));
    set_now_ms(now_ms);
}

/// A monotonic stand-in clock for images with no timer wired yet (the QEMU loopback
/// path): every read advances one "millisecond", so smoltcp timestamps stay monotonic and
/// the in-op grace window always makes progress in a bounded number of calls.
fn counting_now_ms() -> u64 {
    let base = rt_base();
    if base == 0 {
        return 0;
    }
    unsafe {
        let ticks = (base + TICKS_OFF) as *mut u64;
        *ticks += 1;
        *ticks
    }
}

/// The C-ABI twin of [`install_loopback`] for a reset stub that cannot call Rust
/// generics: wires the loopback stack over the internal counting clock. An AOT image's
/// boot sequence calls this once before the program entry. Every image booting through
/// here links the Tier-2 PARKING socket seams -- a would-block parks the green thread into
/// the reactor's one real wait, where the same drive work happens anyway -- so it installs
/// with grace 0; the scheduler-less tier's 50 ms in-op grace would be pure per-op latency
/// on this path.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_support_init_loopback() {
    install_loopback_with_grace(counting_now_ms, 0);
}

/// Runs `operation` on the installed backend, or reports the error sentinel.
fn with_net<T>(error: T, operation: impl FnOnce(&mut dyn NetBackend) -> T) -> T {
    match rt_state().and_then(|state| state.net.as_deref_mut()) {
        Some(backend) => operation(backend),
        None => error,
    }
}

/// Folds a `NetResult<usize>` into the managed sentinel space.
fn fold(result: NetResult<usize>) -> i32 {
    match result {
        NetResult::Ready(n) => n as i32,
        NetResult::WouldBlock => WOULD_BLOCK,
        NetResult::Error => SOCK_ERROR,
    }
}

/// A borrowed byte slice from a raw `(ptr, len)` pair (an empty slice for a null pointer,
/// so a zero-length managed array crosses safely).
///
/// # Safety
/// `ptr` must reference `len` readable bytes when non-null (the AOT passes `array + 4`
/// with the array's own length word, which upholds this).
unsafe fn in_slice<'a>(ptr: *const u8, len: u32) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(ptr, len as usize) }
    }
}

/// The mutable twin of [`in_slice`].
///
/// # Safety
/// `ptr` must reference `len` writable bytes when non-null.
unsafe fn out_slice<'a>(ptr: *mut u8, len: u32) -> &'a mut [u8] {
    if ptr.is_null() || len == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(ptr, len as usize) }
    }
}

/// The text of a managed string, which crosses as the address of its UTF-16 units and their number. A unit that is half of a
/// character becomes U+FFFD, which no host name holds.
///
/// # Safety
/// `units` must reference `len` readable units when non-null.
unsafe fn managed_text(units: *const u16, len: u32) -> alloc::string::String {
    let units: &[u16] = if units.is_null() || len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(units, len as usize) }
    };
    char::decode_utf16(units.iter().copied()).map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

/// `Dns.ResolveHost(host, buffer, lengths)`: resolves `host` through the installed backend. Address `i`'s
/// network-order bytes go to `buffer[i * 16 ..]` and its byte length (4 or 16) to `lengths[i]`, for as
/// many addresses as both arrays hold. Answers the count, or -1 when the name did not resolve or no
/// backend is installed -- the managed side throws `SocketException` for either.
///
/// `host` is the managed string's UTF-16 units; a host name is ASCII, and a unit that is not decodes to
/// a character no name matches.
///
/// # Safety
/// `host` must reference `host_len` readable units, `buffer` `buffer_len` writable bytes, and `lengths`
/// `lengths_len` writable `i32`s, as the AOT's `(array + 4, array.Length)` pairs do.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_resolve_host(
    host: *const u16,
    host_len: u32,
    buffer: *mut u8,
    buffer_len: u32,
    lengths: *mut i32,
    lengths_len: u32,
) -> i32 {
    let name = unsafe { managed_text(host, host_len) };
    let out = unsafe { out_slice(buffer, buffer_len) };
    let lengths: &mut [i32] = if lengths.is_null() || lengths_len == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(lengths, lengths_len as usize) }
    };
    with_opened_net(-1, |net| {
        let addresses = net.resolve(&name);
        let mut count = 0usize;
        for address in &addresses {
            let at = count * 16;
            if count == lengths.len() || at + address.len() > out.len() || address.len() > 16 {
                break;
            }
            out[at..at + address.len()].copy_from_slice(address);
            lengths[count] = address.len() as i32;
            count += 1;
        }
        if count == 0 { -1 } else { count as i32 }
    })
}

/// `Socket.ConnectStart(addr, port)`: opens a TCP socket and begins connecting; the
/// handle, or an error sentinel. `addr` = 4 (IPv4) or 16 (IPv6) network-order bytes.
///
/// # Safety
/// `addr` must reference `addr_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_connect_start(addr: *const u8, addr_len: u32, port: u32) -> i32 {
    let address = unsafe { in_slice(addr, addr_len) };
    with_opened_net(SOCK_ERROR, |net| match net.tcp_connect(address, port as u16) {
        NetResult::Ready(handle) => handle as i32,
        NetResult::WouldBlock => WOULD_BLOCK,
        NetResult::Error => SOCK_ERROR,
    })
}

/// `Socket.ConnectPoll(handle)`: 0 connected, -1 still connecting, -2 failed.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_connect_poll(handle: i32) -> i32 {
    with_net(SOCK_ERROR, |net| match net.connect_check(handle as u32) {
        NetResult::Ready(()) => 0,
        NetResult::WouldBlock => {
            net.register(handle as u32, Interest::Write);
            WOULD_BLOCK
        }
        NetResult::Error => SOCK_ERROR,
    })
}

/// `Socket.ListenStart(addr, port, backlog)`: a bound + listening handle, or an error.
///
/// # Safety
/// `addr` must reference `addr_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_listen_start(
    addr: *const u8,
    addr_len: u32,
    port: u32,
    backlog: i32,
) -> i32 {
    let address = unsafe { in_slice(addr, addr_len) };
    with_opened_net(SOCK_ERROR, |net| {
        match net.tcp_listen(address, port as u16, backlog) {
            NetResult::Ready(handle) => handle as i32,
            NetResult::WouldBlock => WOULD_BLOCK,
            NetResult::Error => SOCK_ERROR,
        }
    })
}

/// `Socket.AcceptPoll(handle)`: a connected socket handle, -1 none pending, -2 error.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_accept_poll(handle: i32) -> i32 {
    with_net(SOCK_ERROR, |net| match net.accept(handle as u32) {
        NetResult::Ready(socket) => socket as i32,
        NetResult::WouldBlock => {
            net.register(handle as u32, Interest::Read);
            WOULD_BLOCK
        }
        NetResult::Error => SOCK_ERROR,
    })
}

/// `Socket.SendPoll(handle, buffer, offset, count)` with the slice pre-offset by the
/// caller: bytes accepted, -1 would-block, -2 error.
///
/// # Safety
/// `buf` must reference `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_send_poll(handle: i32, buf: *const u8, len: u32) -> i32 {
    let bytes = unsafe { in_slice(buf, len) };
    with_net(SOCK_ERROR, |net| {
        let result = net.send(handle as u32, bytes);
        if matches!(result, NetResult::WouldBlock) {
            net.register(handle as u32, Interest::Write);
        }
        fold(result)
    })
}

/// `Socket.ReceivePoll(handle, buffer, offset, count)` with the slice pre-offset by the
/// caller: bytes read (0 = clean close), -1 would-block, -2 error.
///
/// # Safety
/// `buf` must reference `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_recv_poll(handle: i32, buf: *mut u8, len: u32) -> i32 {
    let bytes = unsafe { out_slice(buf, len) };
    with_net(SOCK_ERROR, |net| {
        let result = net.recv(handle as u32, bytes);
        if matches!(result, NetResult::WouldBlock) {
            net.register(handle as u32, Interest::Read);
        }
        fold(result)
    })
}

/// `Socket.LocalPort(handle)`: the bound port, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_local_port(handle: i32) -> i32 {
    with_net(-1, |net| match net.local_port(handle as u32) {
        Some(port) => i32::from(port),
        None => -1,
    })
}

/// `Socket.CloseSocket(handle)`.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_close(handle: i32) {
    if let Some(state) = rt_state() {
        state.timeouts.forget(handle as u32);
    }
    with_net((), |net| net.close(handle as u32));
}

/// `Socket.SetRecvTimeout(handle, millis)`: how long a receive on this socket waits for data. 0, which is
/// also a socket's value until this is called, waits for ever.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_set_recv_timeout(handle: i32, millis: i32) {
    if let Some(state) = rt_state() {
        state.timeouts.set(handle as u32, Interest::Read, millis.max(0) as u32);
    }
}

/// When a thread that begins to wait in a receive on `handle` at `now` wakes although nothing came, on the
/// clock of [`lamella_net_now_ms`]; `None` when the socket has no timeout. The scheduler bounds the wait by it.
/// See [`Timeouts::deadline`], for a board without a clock too.
pub fn recv_deadline(handle: i32, now: Option<u64>) -> Option<u64> {
    rt_state().and_then(|state| state.timeouts.deadline(handle as u32, Interest::Read, now))
}

/// `Socket.UdpBind(addr, port)`: a datagram socket's handle, or -2. Port 0 takes a free one.
///
/// # Safety
/// `addr` must reference `addr_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_udp_bind(addr: *const u8, addr_len: u32, port: u32) -> i32 {
    let address = unsafe { in_slice(addr, addr_len) };
    with_opened_net(SOCK_ERROR, |net| match net.udp_bind(address, port as u16) {
        NetResult::Ready(handle) => handle as i32,
        NetResult::WouldBlock => WOULD_BLOCK,
        NetResult::Error => SOCK_ERROR,
    })
}

/// `Socket.UdpSendTo(handle, buffer, offset, count, addr, port)` with the slice pre-offset by the caller: the
/// bytes of the one datagram it sent, -1 would-block, -2 error.
///
/// # Safety
/// `buf` must reference `len` readable bytes, and `addr` `addr_len` of them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_udp_send_to(
    handle: i32,
    buf: *const u8,
    len: u32,
    addr: *const u8,
    addr_len: u32,
    port: u32,
) -> i32 {
    let (bytes, address) = unsafe { (in_slice(buf, len), in_slice(addr, addr_len)) };
    with_net(SOCK_ERROR, |net| {
        let result = net.udp_send_to(handle as u32, bytes, address, port as u16);
        if matches!(result, NetResult::WouldBlock) {
            net.register(handle as u32, Interest::Write);
        }
        fold(result)
    })
}

/// `Socket.UdpReceiveFrom(handle, buffer, offset, count, senderAddr, senderMeta)` with the slice pre-offset by the
/// caller: the bytes of one datagram, -1 would-block, -2 error. The sender's address goes into `sender`, and its
/// length (4 or 16) and port into the two words of `meta`.
///
/// # Safety
/// `buf` must reference `len` writable bytes, `sender` `sender_len` of them, and `meta` `meta_len` writable words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_udp_receive_from(
    handle: i32,
    buf: *mut u8,
    len: u32,
    sender: *mut u8,
    sender_len: u32,
    meta: *mut i32,
    meta_len: u32,
) -> i32 {
    let (bytes, address) = unsafe { (out_slice(buf, len), out_slice(sender, sender_len)) };
    with_net(SOCK_ERROR, |net| match net.udp_recv_from(handle as u32, bytes, address) {
        NetResult::Ready((received, address_len, port)) => {
            if !meta.is_null() && meta_len >= 2 {
                unsafe {
                    meta.write(address_len as i32);
                    meta.add(1).write(i32::from(port));
                }
            }
            received as i32
        }
        NetResult::WouldBlock => {
            net.register(handle as u32, Interest::Read);
            WOULD_BLOCK
        }
        NetResult::Error => SOCK_ERROR,
    })
}

/// `Socket.UdpMaxDatagram(handle)`: the most bytes one datagram of this socket can hold, and 65,536, room for
/// every UDP payload, with no stack installed, as the interpreter answers.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_udp_max_datagram(handle: i32) -> i32 {
    with_net(65_536, |net| i32::try_from(net.udp_max_datagram(handle as u32)).unwrap_or(i32::MAX))
}

/// The scheduler block point's socket wait: block until at least one REGISTERED socket is ready
/// for its interest, or `timeout_ms` elapses, and write the ready handles into `out[..cap]`,
/// returning how many were written (`-1` = no backend installed). `timeout_ms < 0` = block
/// indefinitely (the reactor's `None`); `>= 0` = the millisecond timeout. Interest is registered
/// by the socket ops themselves -- a `connect_poll`/`accept_poll`/`send_poll`/`recv_poll` that
/// returns would-block has already registered the matching Read/Write interest, so a subsequent
/// call here reports that handle once it readies. More than `cap` ready handles are truncated to
/// `cap`; they stay registered and re-report on the next call, so none is lost (matching the
/// reactor's `READY_BATCH` drain). The AOT native scheduler's `ReactorEnv::net_poll` calls this
/// with a stack buffer -- allocation-free at the caller, though the net stack itself allocates.
///
/// # Safety
/// `out` must reference `cap` writable `u32`s when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_net_poll(timeout_ms: i64, out: *mut u32, cap: u32) -> i32 {
    let timeout = if timeout_ms < 0 { None } else { Some(timeout_ms as u64) };
    with_net(-1, |net| {
        let ready = net.poll(timeout);
        if out.is_null() || cap == 0 {
            return 0;
        }
        let slots = unsafe { core::slice::from_raw_parts_mut(out, cap as usize) };
        let n = ready.len().min(slots.len());
        slots[..n].copy_from_slice(&ready[..n]);
        n as i32
    })
}

/// Drop `handle` from the poll-set once its parked waiter is woken (a stale registration must not
/// produce a spurious later wake; a subsequent socket op re-arms it). The AOT scheduler's
/// `ReactorEnv::net_deregister` calls this for each woken io-waiter.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_deregister(handle: i32) {
    with_net((), |net| net.deregister(handle as u32));
}

/// The monotonic millisecond clock the net stack runs on (`0` before a clock is registered) -- the
/// AOT scheduler's `ReactorEnv::now_millis`. A board-independent symbol: it forwards to the SAME
/// `now_ms` the firmware handed the net backend (via [`set_now_ms`] / [`install_loopback`]), so the
/// reactor's timers and smoltcp read ONE timer. The scheduler need not know the board's timer.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_net_now_ms() -> u64 {
    rt_state().and_then(|state| state.now_ms).map_or(0, |clock| clock())
}

#[cfg(feature = "tls-rustls")]
pub use rustls_engine::{RustlsPlatform, install_rustls};
#[cfg(feature = "tls")]
pub use tls::install_mbedtls;
#[cfg(feature = "tls-entry-points")]
pub use tls::{install_tls, remove_tls};

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    /// The region is one for the process, so the tests that initialize it take turns.
    pub(crate) static REGION_IN_USE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// An 8-aligned stand-in for the RAM region the AOT host hands `lamella_net_rt_init_ram`.
    #[repr(align(8))]
    struct Region([u8; 4096]);

    /// THE HEAP IS THE CALLER'S REGION, AND IT TAKES BLOCKS BACK. The state cell and every block
    /// land inside the region, a freed block is the next one handed out, and a thousand
    /// allocate-and-free rounds of a quarter of the region never run it out -- a heap that never
    /// reused a block would run out in the fourth round.
    #[test]
    fn the_heap_carves_the_caller_region_and_reuses_what_is_freed() {
        let _turn = REGION_IN_USE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut region = Region([0u8; 4096]);
        let base = region.0.as_mut_ptr();
        unsafe { lamella_net_rt_init_ram(base, 4096) };
        let inside = |p: *mut u8| (base as usize..base as usize + 4096).contains(&(p as usize));

        let state = rt_state().expect("the state cell is reachable after init");
        assert!(state.net.is_none());

        let layout = core::alloc::Layout::from_size_align(16, 8).unwrap();
        let a = rt_alloc(layout);
        let b = rt_alloc(layout);
        assert!(inside(a) && inside(b) && a != b, "two live blocks, both in the region");
        unsafe { rt_dealloc(a, layout) };
        assert_eq!(rt_alloc(layout), a, "a freed block is the next one of its size handed out");

        let quarter = core::alloc::Layout::from_size_align(1024, 8).unwrap();
        for round in 0..1000 {
            let block = rt_alloc(quarter);
            assert!(inside(block), "round {round}: a block in the region, not null");
            unsafe { rt_dealloc(block, quarter) };
        }

        let huge = core::alloc::Layout::from_size_align(8192, 8).unwrap();
        assert!(rt_alloc(huge).is_null(), "an over-budget request reports OOM as null");
    }

    /// A RECEIVE's TIMEOUT IS ITS SOCKET's, AND CLOSING THE SOCKET ENDS IT. A backend hands a closed socket's
    /// number out again, and the next socket with that number waits for ever until it has a timeout of its own.
    #[test]
    fn a_closed_sockets_receive_timeout_does_not_pass_to_the_next_one() {
        let _turn = REGION_IN_USE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut region = Region([0u8; 4096]);
        unsafe { lamella_net_rt_init_ram(region.0.as_mut_ptr(), 4096) };
        assert_eq!(recv_deadline(3, Some(1_000)), None, "a socket waits for ever until a timeout is set");
        lamella_net_set_recv_timeout(3, 200);
        assert_eq!(recv_deadline(3, Some(1_000)), Some(1_200));
        assert_eq!(recv_deadline(4, Some(1_000)), None, "the socket beside it waits for ever");
        lamella_net_close(3);
        assert_eq!(recv_deadline(3, Some(1_000)), None, "the number's next socket starts without one");
        lamella_net_set_recv_timeout(3, 200);
        lamella_net_set_recv_timeout(3, 0);
        assert_eq!(recv_deadline(3, Some(1_000)), None, "zero takes the timeout off");
    }
}
