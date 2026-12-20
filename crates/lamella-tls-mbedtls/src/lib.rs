//! The DEVICE [`TlsBackend`]: the interpreter's TLS crypto seam over a vendored,
//! size-trimmed mbedTLS (TLS 1.2 client -- see `csrc/lamella_mbedtls_config.h` for the
//! exact profile). Like every implementor of the seam it is a PURE byte transform: the
//! engine holds no socket and never blocks; the managed `SslStream` does all socket I/O
//! and pumps it (`process` / `wants_write`+`write_tls` / `read_tls` /
//! `read_plain`+`write_plain`). Ciphertext moves through in-memory queues that mbedTLS
//! reads and writes via its BIO callbacks, so `MBEDTLS_ERR_SSL_WANT_READ` becomes the
//! seam's "feed me more" -- green-thread parking stays entirely in the managed layer.

#![no_std]
#![allow(unsafe_code)]

extern crate alloc;

pub mod aead;
pub use aead::MbedAead;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicPtr, Ordering};

use lamella_cil_runtime::tls::{
    ClientIdentity, ClockPolicy, IdentityError, PlainRead, TlsBackend, TlsConfigHandle, TlsHandle,
    TlsRecordInput, TlsStack, TlsState, TlsVersion, TlsVersionRange, VerifyMode, session_flag,
};

unsafe extern "C" {
    fn lam_tls_client_new(
        ca_pem: *const u8,
        ca_len: usize,
        own_chain: *const u8,
        own_chain_len: usize,
        own_key: *const u8,
        own_key_len: usize,
        hostname: *const c_char,
        verify_mode: c_int,
        skip_dates: c_int,
        user: *mut c_void,
    ) -> *mut c_void;
    fn lam_tls_identity_check(
        chain: *const u8,
        chain_len: usize,
        key: *const u8,
        key_len: usize,
    ) -> c_int;
    fn lam_tls_handshake(session: *mut c_void) -> c_int;
    fn lam_tls_read(session: *mut c_void, buf: *mut u8, len: usize) -> c_int;
    fn lam_tls_write(session: *mut c_void, buf: *const u8, len: usize) -> c_int;
    fn lam_tls_peer_cert(session: *mut c_void, out: *mut u8, out_len: usize) -> c_int;
    fn lam_tls_peer_alert(session: *mut c_void) -> c_int;
    fn lam_tls_dates_skipped(session: *mut c_void) -> c_int;
    fn lam_tls_report_flags(session: *mut c_void) -> c_int;
    fn lam_tls_close_notify(session: *mut c_void);
    fn lam_tls_close(session: *mut c_void);
}

const SHIM_WANT: c_int = -1;
const SHIM_CLOSED: c_int = -2;

/// `lam_tls_identity_check`'s answers (the shim's `LAM_ID_*`).
const SHIM_ID_CERTIFICATE: c_int = -1;
const SHIM_ID_KEY: c_int = -2;
const SHIM_ID_MISMATCH: c_int = -3;

/// The registered hardware entropy source (`None` until the embedder provides one).
/// Stored as a raw fn pointer so registration works from a bare-metal boot path.
static ENTROPY_SOURCE: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the entropy source every session's CTR_DRBG seeds from. The function fills
/// the buffer with hardware randomness and returns `true`; returning `false` fails the
/// consuming operation loudly. A device points this at its TRNG; host conformance tests
/// supply a process-local source.
pub fn set_entropy_source(source: fn(&mut [u8]) -> bool) {
    ENTROPY_SOURCE.store(source as *mut (), Ordering::Release);
}

/// The registered wall-clock source (`None` until the embedder provides one). Stored as a
/// raw fn pointer so registration works from a bare-metal boot path, like the entropy source.
static TIME_SOURCE: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the wall clock certificate validity WINDOWS are checked against (the current
/// time in Unix seconds; 0 = "never set"). Point this at the SAME clock the managed
/// `SystemClock` manages -- an RTC, a synced counter, or a baked build-time floor -- because
/// two things read it and must agree: the engine's date check, and the default
/// [`ClockPolicy::Adaptive`] resolution ("is the clock set" = a nonzero reading at session
/// creation). Without a source the clock reads 0: under the default policy the validity
/// window is tolerated and RECORDED (the clockless leap-of-faith rung); under a forced
/// [`ClockPolicy::Require`] every real certificate pre-dates "now", so a REQUIRED
/// (pinned-cert / system-root) verify fails "not yet valid" LOUDLY -- fail closed. The
/// accept-any test path (VERIFY_NONE) never consults it.
pub fn set_time_source(source: fn() -> u64) {
    TIME_SOURCE.store(source as *mut (), Ordering::Release);
}

/// The registered system-root lookup (`None` until the firmware provides one). Stored as a raw
/// fn pointer, like the entropy/time sources, so registration works from a bare-metal boot path.
/// The signature returns the `index`-th bundled root whose subject DN equals the given issuer DN.
static SYSTEM_ROOTS: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the bundled system root store the `SystemRoots` verify mode trusts. `lookup(issuer,
/// index)` returns the `index`-th root DER whose subject DN equals `issuer` (a child certificate's
/// raw issuer Name), or `None` when there are no more matches -- exactly `lamella_tls_roots::
/// roots_for_issuer(issuer).nth(index)`. Until this is registered `SystemRoots` fails at
/// configuration (a device carries no ambient platform store); a firmware that wants system-root
/// trust links the `lamella-tls-roots` bundle and registers its lookup here, once at boot.
pub fn set_system_roots(lookup: fn(&[u8], usize) -> Option<&'static [u8]>) {
    SYSTEM_ROOTS.store(lookup as *mut (), Ordering::Release);
}

/// Whether a system-root store has been registered.
fn system_roots_available() -> bool {
    !SYSTEM_ROOTS.load(Ordering::Acquire).is_null()
}

/// C hook (`csrc/lamella_tls_shim.c` -> the lazy `lam_ca_cb`): the `index`-th bundled root whose
/// subject DN equals the `issuer` DN, or null when no more match. `*out_len` receives the DER
/// length.
///
/// Safety: mbedTLS passes a valid `issuer`/`issuer_len` pair and a writable `out_len`.
#[unsafe(no_mangle)]
extern "C" fn lamella_tls_root_der(
    issuer: *const u8,
    issuer_len: usize,
    index: usize,
    out_len: *mut usize,
) -> *const u8 {
    let lookup = SYSTEM_ROOTS.load(Ordering::Acquire);
    if lookup.is_null() || issuer.is_null() || out_len.is_null() {
        return core::ptr::null();
    }
    let lookup: fn(&[u8], usize) -> Option<&'static [u8]> =
        unsafe { core::mem::transmute(lookup) };
    let issuer_dn = unsafe { core::slice::from_raw_parts(issuer, issuer_len) };
    match lookup(issuer_dn, index) {
        Some(der) => {
            unsafe { *out_len = der.len() };
            der.as_ptr()
        }
        None => core::ptr::null(),
    }
}

/// The current wall clock in Unix seconds from the registered source, or 0 (the epoch --
/// "never set") without one. BOTH clock consumers read this one value -- the C engine's
/// date check ([`lamella_tls_time`]) and the [`ClockPolicy::Adaptive`] resolution at
/// session creation -- so the skip decision and the window check can never disagree.
fn wall_clock_seconds() -> u64 {
    let source = TIME_SOURCE.load(Ordering::Acquire);
    if source.is_null() {
        return 0;
    }
    let source: fn() -> u64 = unsafe { core::mem::transmute(source) };
    source()
}

/// C hook (`csrc/lamella_tls_shim.c` -> `lamella_mbedtls_time`): the current time in Unix
/// seconds, or 0 when no source is registered.
#[unsafe(no_mangle)]
extern "C" fn lamella_tls_time() -> i64 {
    wall_clock_seconds() as i64
}

/// C hook (`csrc/lamella_tls_shim.c` -> `mbedtls_hardware_poll`): fills `output` from the
/// registered source; nonzero = failure (no source registered, or the source failed).
///
/// Safety: called by mbedTLS with a valid `output`/`len` pair describing writable memory.
#[unsafe(no_mangle)]
extern "C" fn lamella_entropy_poll(output: *mut u8, len: usize) -> c_int {
    let source = ENTROPY_SOURCE.load(Ordering::Acquire);
    if source.is_null() || output.is_null() {
        return 1;
    }
    let source: fn(&mut [u8]) -> bool = unsafe { core::mem::transmute(source) };
    let buffer = unsafe { core::slice::from_raw_parts_mut(output, len) };
    if source(buffer) { 0 } else { 1 }
}


/// The pool size. On a device: one session's record buffers (16 KiB in + 4 KiB out) +
/// ssl/x509 state + bignum churn peak, with working headroom for a FULL chain
/// verification -- parsing the peer's chain and the matching root plus the ECDSA/RSA
/// verify bignums peaks well past what an AcceptAny session needs (32 KiB serves
/// AcceptAny but starves SystemRoots/Report verification into alloc-fail handshake
/// aborts). An embedder wanting concurrent sessions grows this and its RAM
/// budget together. On a HOST the pool is roomier: the conformance tests run sessions in
/// parallel test threads, and host RAM is not the scarce resource the pool exists to
/// discipline.
const POOL_BYTES: usize = if cfg!(target_os = "none") { DEVICE_POOL_BYTES } else { 128 * 1024 };

/// Block granularity and payload alignment: every block size is a multiple of this, and
/// headers are one unit so payloads stay aligned.
const ALLOC_UNIT: usize = 16;

#[allow(dead_code)]
#[repr(align(16))]
struct Pool([u8; POOL_BYTES]);

static mut POOL: Pool = Pool([0; POOL_BYTES]);

/// A free block's header: its total size (header included) and the next free block by
/// ascending address (address order is what makes coalescing a neighbor check).
#[repr(C)]
struct FreeBlock {
    size: usize,
    next: *mut FreeBlock,
}

/// The free-list head. Null until [`pool_init`] links the whole pool as one block;
/// `FREE_INIT` marks initialization done even when the list is momentarily empty (fully
/// allocated).
static mut FREE_HEAD: *mut FreeBlock = core::ptr::null_mut();
static mut FREE_INIT: bool = false;

/// The pool's spin guard. A device pumps one session on one thread (uncontended, so this
/// costs one uncontended CAS per call); the HOST conformance tests run in cargo's
/// parallel test threads and genuinely contend.
static POOL_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Bytes the pool has handed out and not had back, headers and rounding included, and the most it
/// has held at once since [`reset_pool_peak`]. Both change only under [`POOL_LOCK`].
static mut POOL_IN_USE: usize = 0;
static mut POOL_PEAK: usize = 0;

/// The most the mbedTLS pool has held at once since the last [`reset_pool_peak`], in bytes,
/// headers and rounding included. A host test reads it to show that a handshake fits a device's
/// pool, which is smaller than a host's ([`POOL_BYTES`]): a host pool that big would never refuse
/// an allocation the device's would.
#[must_use]
pub fn pool_peak_bytes() -> usize {
    with_pool(|| unsafe { *core::ptr::addr_of!(POOL_PEAK) })
}

/// Starts a new high-water mark at what the pool holds now.
pub fn reset_pool_peak() {
    with_pool(|| unsafe { *core::ptr::addr_of_mut!(POOL_PEAK) = *core::ptr::addr_of!(POOL_IN_USE) });
}

/// The pool's size on a device, in bytes: what [`pool_peak_bytes`] must stay under for a session
/// to run on a board.
pub const DEVICE_POOL_BYTES: usize = 48 * 1024;

/// Runs `body` holding the pool lock.
fn with_pool<T>(body: impl FnOnce() -> T) -> T {
    while POOL_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let result = body();
    POOL_LOCK.store(false, Ordering::Release);
    result
}

/// Lazily links the whole pool as a single free block.
///
/// Safety: single-threaded contract; called only from the allocator entry points.
unsafe fn pool_init() {
    unsafe {
        if *core::ptr::addr_of!(FREE_INIT) {
            return;
        }
        let head = core::ptr::addr_of_mut!(POOL).cast::<FreeBlock>();
        (*head).size = POOL_BYTES;
        (*head).next = core::ptr::null_mut();
        *core::ptr::addr_of_mut!(FREE_HEAD) = head;
        *core::ptr::addr_of_mut!(FREE_INIT) = true;
    }
}

/// C hook: `calloc` for mbedTLS over the pool -- first fit, split when the remainder can
/// hold a block, zeroed per calloc's contract. An allocated block's header keeps its size
/// for [`lamella_mbedtls_free`].
///
/// Safety: pure allocator; returns null on overflow or exhaustion (mbedTLS handles null).
#[unsafe(no_mangle)]
extern "C" fn lamella_mbedtls_calloc(count: usize, size: usize) -> *mut c_void {
    let Some(payload) = count.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let Some(raw) = payload.checked_add(ALLOC_UNIT) else {
        return core::ptr::null_mut();
    };
    let needed = (raw + ALLOC_UNIT - 1) & !(ALLOC_UNIT - 1);
    with_pool(|| unsafe {
        pool_init();
        let mut prev: *mut FreeBlock = core::ptr::null_mut();
        let mut current = *core::ptr::addr_of!(FREE_HEAD);
        while !current.is_null() {
            if (*current).size >= needed {
                let remainder = (*current).size - needed;
                let successor = if remainder >= ALLOC_UNIT * 2 {
                    let tail = current.cast::<u8>().add(needed).cast::<FreeBlock>();
                    (*tail).size = remainder;
                    (*tail).next = (*current).next;
                    (*current).size = needed;
                    tail
                } else {
                    (*current).next
                };
                if prev.is_null() {
                    *core::ptr::addr_of_mut!(FREE_HEAD) = successor;
                } else {
                    (*prev).next = successor;
                }
                let block = current.cast::<u8>();
                *core::ptr::addr_of_mut!(POOL_IN_USE) += (*current).size;
                if *core::ptr::addr_of!(POOL_IN_USE) > *core::ptr::addr_of!(POOL_PEAK) {
                    *core::ptr::addr_of_mut!(POOL_PEAK) = *core::ptr::addr_of!(POOL_IN_USE);
                }
                block.cast::<usize>().write((*current).size);
                let user = block.add(ALLOC_UNIT);
                core::ptr::write_bytes(user, 0, payload);
                return user.cast();
            }
            prev = current;
            current = (*current).next;
        }
        core::ptr::null_mut()
    })
}

/// C hook: `free` for [`lamella_mbedtls_calloc`] blocks -- inserts by address and
/// coalesces with adjacent free neighbors, so churn cannot fragment the pool away.
///
/// Safety: `pointer` is null or a payload pointer this module's calloc returned.
#[unsafe(no_mangle)]
extern "C" fn lamella_mbedtls_free(pointer: *mut c_void) {
    if pointer.is_null() {
        return;
    }
    with_pool(|| unsafe {
        let block = pointer.cast::<u8>().sub(ALLOC_UNIT).cast::<FreeBlock>();
        let size = block.cast::<usize>().read();
        (*block).size = size;
        *core::ptr::addr_of_mut!(POOL_IN_USE) -= size;
        let mut prev: *mut FreeBlock = core::ptr::null_mut();
        let mut current = *core::ptr::addr_of!(FREE_HEAD);
        while !current.is_null() && current < block {
            prev = current;
            current = (*current).next;
        }
        (*block).next = current;
        if prev.is_null() {
            *core::ptr::addr_of_mut!(FREE_HEAD) = block;
        } else {
            (*prev).next = block;
        }
        if !current.is_null() && block.cast::<u8>().add((*block).size) == current.cast::<u8>() {
            (*block).size += (*current).size;
            (*block).next = (*current).next;
        }
        if !prev.is_null() && prev.cast::<u8>().add((*prev).size) == block.cast::<u8>() {
            (*prev).size += (*block).size;
            (*prev).next = (*block).next;
        }
    });
}

/// The ciphertext queues one session shares with mbedTLS's BIO callbacks. Boxed to a
/// stable address (the C side holds the pointer for the session's whole life).
struct BioState {
    /// Ciphertext from the socket: `read_tls` fills, the BIO recv callback drains.
    incoming: VecDeque<u8>,
    /// Ciphertext to the socket: the BIO send callback fills, `write_tls` drains.
    outgoing: VecDeque<u8>,
}

/// C hook (BIO send): queue outgoing ciphertext. Accepts everything offered.
///
/// Safety: `user` is the live `BioState` this module handed to `lam_tls_client_new`;
/// `buf`/`len` describe readable memory owned by mbedTLS for the call.
#[unsafe(no_mangle)]
extern "C" fn lamella_bio_send(user: *mut c_void, buf: *const u8, len: usize) -> c_int {
    let bio = unsafe { &mut *user.cast::<BioState>() };
    let bytes = unsafe { core::slice::from_raw_parts(buf, len) };
    bio.outgoing.extend(bytes.iter().copied());
    len.min(c_int::MAX as usize) as c_int
}

/// C hook (BIO recv): dequeue incoming ciphertext; `0` = nothing queued (the shim maps it
/// to `MBEDTLS_ERR_SSL_WANT_READ`).
///
/// Safety: as [`lamella_bio_send`], with `buf` writable.
#[unsafe(no_mangle)]
extern "C" fn lamella_bio_recv(user: *mut c_void, buf: *mut u8, len: usize) -> c_int {
    let bio = unsafe { &mut *user.cast::<BioState>() };
    let out = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    let take = out.len().min(bio.incoming.len());
    for slot in out.iter_mut().take(take) {
        *slot = bio.incoming.pop_front().expect("length checked");
    }
    take.min(c_int::MAX as usize) as c_int
}

/// A prepared client configuration: the trust decision plus (for pinned mode) the root
/// bundle, and the client's own identity when it has one, applied when a session is created.
#[derive(PartialEq)]
struct StoredConfig {
    verify: VerifyMode,
    /// PEM roots, NUL-terminated the way mbedTLS's PEM parser expects.
    roots: Option<Vec<u8>>,
    identity: Option<StoredIdentity>,
}

/// A client identity as a configuration keeps it: each part as given, with the NUL mbedTLS's PEM
/// parser expects after PEM text (see [`for_mbedtls`]).
#[derive(PartialEq)]
struct StoredIdentity {
    chain: Vec<u8>,
    key: Vec<u8>,
}

impl Drop for StoredIdentity {
    /// The private key is overwritten before its memory goes back to the allocator. `fill` alone
    /// may be dropped as a write nothing reads; the fence keeps it.
    fn drop(&mut self) {
        self.key.fill(0);
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}

/// `bytes` as mbedTLS's parsers read them: PEM text gains the NUL that tells them it is PEM (and
/// that its length counts), and DER stays exact, because a trailing byte is not part of the
/// encoding.
fn for_mbedtls(bytes: &[u8]) -> Vec<u8> {
    let mut copy = Vec::with_capacity(bytes.len() + 1);
    copy.extend_from_slice(bytes);
    if bytes.windows(10).any(|window| window == b"-----BEGIN") && bytes.last() != Some(&0) {
        copy.push(0);
    }
    copy
}

/// Checks `identity` in the shim: both parts parse and the key is the leaf's. The check draws on
/// the entropy source, which the caller has confirmed is registered.
fn check_in_shim(identity: &StoredIdentity) -> Result<(), IdentityError> {
    let answer = unsafe {
        lam_tls_identity_check(
            identity.chain.as_ptr(),
            identity.chain.len(),
            identity.key.as_ptr(),
            identity.key.len(),
        )
    };
    match answer {
        0 => Ok(()),
        SHIM_ID_CERTIFICATE => Err(IdentityError::Certificate),
        SHIM_ID_KEY => Err(IdentityError::Key),
        SHIM_ID_MISMATCH => Err(IdentityError::Mismatch),
        _ => Err(IdentityError::Configuration),
    }
}

/// A live session: the C-side handle plus the shared BIO queues and the seam state.
struct Session {
    shim: *mut c_void,
    bio: *mut BioState,
    input: TlsRecordInput,
    peeked: Option<u8>,
    established: bool,
    closed: bool,
    write_closed: bool,
    failed: bool,
    /// Whether this is a [`VerifyMode::Report`] session, so `session_flags` reads the
    /// post-handshake verification findings (`lam_tls_report_flags`) too.
    report: bool,
}

impl Session {
    fn read_plain(&mut self, out: &mut [u8]) -> PlainRead {
        if self.failed {
            return PlainRead::Failed;
        }
        if self.closed {
            return PlainRead::Closed;
        }
        if out.is_empty() {
            return PlainRead::Data(0);
        }
        if let Some(byte) = self.peeked.take() {
            out[0] = byte;
            return PlainRead::Data(1);
        }
        let rc = unsafe { lam_tls_read(self.shim, out.as_mut_ptr(), out.len()) };
        match rc {
            n if n > 0 => PlainRead::Data(n as usize),
            SHIM_WANT | 0 => {
                let result = self.input.needs_input(!self.established);
                self.failed = result == PlainRead::Failed;
                self.closed = result == PlainRead::Closed;
                result
            }
            SHIM_CLOSED => {
                self.closed = true;
                self.write_closed = true;
                PlainRead::Closed
            }
            _ => {
                self.failed = true;
                PlainRead::Failed
            }
        }
    }
}

/// The device TLS engine. A handle is an index into `configs` or `sessions`, the same shape as
/// the host backend, so the managed pump cannot tell them apart.
///
/// Neither table grows with the number of handshakes. A configuration is stored once however
/// often it is asked for, and a closed session's slot is reused, so a program that makes a request
/// every minute runs in the memory its first request took.
#[derive(Default)]
pub struct MbedTlsDevice {
    configs: Vec<StoredConfig>,
    sessions: Vec<Option<Session>>,
    /// The `surface.net.tls.clock` policy (default [`ClockPolicy::Adaptive`]: full window
    /// validation whenever the registered time source reads nonzero, tolerate-and-record only
    /// while it was never set). The firmware sets a FORCE from its build knob when it wants the
    /// non-adaptive behavior; the resolution is taken per session, at creation.
    clock_policy: ClockPolicy,
    /// The `surface.net.tls.version` pin (default: the whole modern range). This engine is compiled
    /// TLS 1.2-only, so a pin that DEMANDS a newer version is rejected loudly at configuration.
    version_range: TlsVersionRange,
}

impl core::fmt::Debug for MbedTlsDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MbedTlsDevice")
            .field("configs", &self.configs.len())
            .field("sessions", &self.sessions.len())
            .finish()
    }
}

impl MbedTlsDevice {
    /// A fresh engine. The embedder must have registered an entropy source
    /// ([`set_entropy_source`]) before the first session is created.
    #[must_use]
    pub fn new() -> MbedTlsDevice {
        MbedTlsDevice::default()
    }

    /// Sets the `surface.net.tls.clock` policy the firmware selected at build (default
    /// [`ClockPolicy::Adaptive`]: sessions harden to full window validation the moment the
    /// registered time source reads a real clock -- an RTC, a seed, or a synced `SystemClock` --
    /// and tolerate-and-record only while it was never set). [`ClockPolicy::Require`] forces
    /// fail-closed even clockless; [`ClockPolicy::SkipWithWarning`] forces the recorded date
    /// skip even with a clock (testing).
    pub fn set_clock_policy(&mut self, policy: ClockPolicy) {
        self.clock_policy = policy;
    }

    /// Sets the `surface.net.tls.version` pin (default: the whole modern range). This engine is
    /// TLS 1.2-only; a pin whose whole window is newer than TLS 1.2 makes every client
    /// configuration fail loudly (there is no supported version to negotiate). A pin that merely
    /// disallows a version this engine never offered is inert.
    pub fn set_version_range(&mut self, range: TlsVersionRange) {
        self.version_range = range;
    }

    fn session_mut(&mut self, tls: TlsHandle) -> Option<&mut Session> {
        self.sessions.get_mut(tls as usize).and_then(Option::as_mut)
    }

    /// [`TlsBackend::client_config`], with or without a client identity. The identity is checked
    /// before anything is stored, so a stored configuration's pair is known good and a session only
    /// parses it.
    fn configure_client(
        &mut self,
        verify: VerifyMode,
        roots_pem: Option<&[u8]>,
        identity: Option<StoredIdentity>,
    ) -> Result<TlsConfigHandle, IdentityError> {
        if ENTROPY_SOURCE.load(Ordering::Acquire).is_null() {
            return Err(IdentityError::Configuration);
        }
        if !self.version_range.is_valid() || !self.version_range.admits(TlsVersion::Tls12) {
            return Err(IdentityError::Configuration);
        }
        if let Some(identity) = &identity {
            check_in_shim(identity)?;
        }
        let roots = match verify {
            VerifyMode::SystemRoots => {
                if !system_roots_available() {
                    return Err(IdentityError::Configuration);
                }
                None
            }
            VerifyMode::PinnedCert => {
                let pem = roots_pem.ok_or(IdentityError::Configuration)?;
                if pem.is_empty() {
                    return Err(IdentityError::Configuration);
                }
                let mut bundle = pem.to_vec();
                bundle.push(0);
                Some(bundle)
            }
            VerifyMode::AcceptAny => None,
            VerifyMode::Report => roots_pem.filter(|pem| !pem.is_empty()).map(|pem| {
                let mut bundle = pem.to_vec();
                bundle.push(0);
                bundle
            }),
        };
        let stored = StoredConfig { verify, roots, identity };
        if let Some(index) = self.configs.iter().position(|existing| *existing == stored) {
            return Ok(index as TlsConfigHandle);
        }
        self.configs.push(stored);
        Ok((self.configs.len() - 1) as TlsConfigHandle)
    }
}

impl Drop for MbedTlsDevice {
    fn drop(&mut self) {
        for index in 0..self.sessions.len() {
            self.close(index as TlsHandle);
        }
    }
}

impl TlsBackend for MbedTlsDevice {
    /// The single compiled-in stack: mbedTLS.
    fn default_stack(&self) -> i32 {
        1
    }

    fn client_config(
        &mut self,
        _stack: TlsStack,
        verify: VerifyMode,
        roots_pem: Option<&[u8]>,
    ) -> Option<TlsConfigHandle> {
        self.configure_client(verify, roots_pem, None).ok()
    }

    fn client_config_identity(
        &mut self,
        _stack: TlsStack,
        verify: VerifyMode,
        roots_pem: Option<&[u8]>,
        identity: ClientIdentity<'_>,
    ) -> Result<TlsConfigHandle, IdentityError> {
        let identity = StoredIdentity {
            chain: for_mbedtls(identity.chain),
            key: for_mbedtls(identity.key),
        };
        self.configure_client(verify, roots_pem, Some(identity))
    }

    fn client_config_with_versions(
        &mut self,
        stack: TlsStack,
        verify: VerifyMode,
        roots_pem: Option<&[u8]>,
        identity: Option<ClientIdentity<'_>>,
        versions: TlsVersionRange,
    ) -> Result<TlsConfigHandle, IdentityError> {
        if !versions.admits(TlsVersion::Tls12) {
            return Err(IdentityError::Configuration);
        }
        match identity {
            Some(id) => self.client_config_identity(stack, verify, roots_pem, id),
            None => self.configure_client(verify, roots_pem, None),
        }
    }

    fn check_identity(&mut self, identity: ClientIdentity<'_>) -> Result<(), IdentityError> {
        if ENTROPY_SOURCE.load(Ordering::Acquire).is_null() {
            return Err(IdentityError::Configuration);
        }
        check_in_shim(&StoredIdentity {
            chain: for_mbedtls(identity.chain),
            key: for_mbedtls(identity.key),
        })
    }

    fn peer_alert(&mut self, tls: TlsHandle) -> Option<u8> {
        let session = self.session_mut(tls)?;
        u8::try_from(unsafe { lam_tls_peer_alert(session.shim) }).ok()
    }

    fn client_only(&self) -> bool {
        true
    }

    fn server_config(
        &mut self,
        _stack: TlsStack,
        _identity_pfx: &[u8],
        _password: &str,
    ) -> Option<TlsConfigHandle> {
        None
    }

    fn client_new(&mut self, config: TlsConfigHandle, hostname: &str) -> Option<TlsHandle> {
        let stored = self.configs.get(config as usize)?;
        let stored_verify = stored.verify;
        if hostname.as_bytes().contains(&0) {
            return None;
        }
        let mut hostname_z = Vec::with_capacity(hostname.len() + 1);
        hostname_z.extend_from_slice(hostname.as_bytes());
        hostname_z.push(0);

        let verify_mode: c_int = match stored.verify {
            VerifyMode::PinnedCert => 0,
            VerifyMode::AcceptAny => 1,
            VerifyMode::SystemRoots => 2,
            VerifyMode::Report => 3,
        };
        let tolerate_window = match self.clock_policy {
            ClockPolicy::Adaptive => wall_clock_seconds() == 0,
            ClockPolicy::Require => false,
            ClockPolicy::SkipWithWarning => true,
        };
        let skip_dates: c_int =
            c_int::from(tolerate_window && stored.verify != VerifyMode::AcceptAny);
        let (ca_ptr, ca_len) = match &stored.roots {
            Some(bundle) => (bundle.as_ptr(), bundle.len()),
            None => (core::ptr::null(), 0),
        };
        let (chain_ptr, chain_len, key_ptr, key_len) = match &stored.identity {
            Some(identity) => (
                identity.chain.as_ptr(),
                identity.chain.len(),
                identity.key.as_ptr(),
                identity.key.len(),
            ),
            None => (core::ptr::null(), 0, core::ptr::null(), 0),
        };

        let bio = Box::into_raw(Box::new(BioState {
            incoming: VecDeque::new(),
            outgoing: VecDeque::new(),
        }));
        let shim = unsafe {
            lam_tls_client_new(
                ca_ptr,
                ca_len,
                chain_ptr,
                chain_len,
                key_ptr,
                key_len,
                hostname_z.as_ptr().cast::<c_char>(),
                verify_mode,
                skip_dates,
                bio.cast::<c_void>(),
            )
        };
        if shim.is_null() {
            drop(unsafe { Box::from_raw(bio) });
            return None;
        }
        let session = Session {
            shim,
            bio,
            input: TlsRecordInput::default(),
            peeked: None,
            established: false,
            closed: false,
            write_closed: false,
            failed: false,
            report: stored_verify == VerifyMode::Report,
        };
        let index = match self.sessions.iter().position(Option::is_none) {
            Some(free) => {
                self.sessions[free] = Some(session);
                free
            }
            None => {
                self.sessions.push(Some(session));
                self.sessions.len() - 1
            }
        };
        Some(index as TlsHandle)
    }

    fn server_new(&mut self, _config: TlsConfigHandle) -> Option<TlsHandle> {
        None
    }

    fn process(&mut self, tls: TlsHandle) -> TlsState {
        let Some(session) = self.session_mut(tls) else {
            return TlsState::Error;
        };
        if session.failed {
            return TlsState::Error;
        }
        if !session.established {
            match unsafe { lam_tls_handshake(session.shim) } {
                1 => session.established = true,
                0 if !session.input.eof() => return TlsState::Handshaking,
                _ => {
                    session.failed = true;
                    return TlsState::Error;
                }
            }
        }
        if session.closed {
            TlsState::Closed
        } else if session.input.eof() && session.peeked.is_none() {
            // Mbed TLS decrypts on read. Ask for a byte to distinguish
            // buffered data from an alert or a request for more input.
            let mut byte = [0];
            match session.read_plain(&mut byte) {
                PlainRead::Data(_) => {
                    session.peeked = Some(byte[0]);
                    TlsState::Established
                }
                PlainRead::Closed => TlsState::Closed,
                PlainRead::Failed => TlsState::Error,
            }
        } else {
            TlsState::Established
        }
    }

    fn wants_write(&mut self, tls: TlsHandle) -> bool {
        match self.session_mut(tls) {
            Some(session) => unsafe { !(*session.bio).outgoing.is_empty() },
            None => false,
        }
    }

    fn write_tls(&mut self, tls: TlsHandle, out: &mut [u8]) -> usize {
        let Some(session) = self.session_mut(tls) else {
            return 0;
        };
        let bio = unsafe { &mut *session.bio };
        let take = out.len().min(bio.outgoing.len());
        for slot in out.iter_mut().take(take) {
            *slot = bio.outgoing.pop_front().expect("length checked");
        }
        take
    }

    fn read_tls(&mut self, tls: TlsHandle, input: &[u8]) -> usize {
        let Some(session) = self.session_mut(tls) else {
            return 0;
        };
        if session.input.eof() || session.closed || session.failed {
            return 0;
        }
        session.input.received(input);
        let bio = unsafe { &mut *session.bio };
        bio.incoming.extend(input.iter().copied());
        input.len()
    }

    fn read_plain(&mut self, tls: TlsHandle, out: &mut [u8]) -> PlainRead {
        match self.session_mut(tls) {
            Some(session) => session.read_plain(out),
            None => PlainRead::Failed,
        }
    }

    fn write_plain(&mut self, tls: TlsHandle, input: &[u8]) -> Option<usize> {
        let session = self.session_mut(tls)?;
        if session.failed || session.write_closed
            || session.input.needs_input(!session.established) == PlainRead::Failed
        {
            return None;
        }
        if input.is_empty() {
            return Some(0);
        }
        let rc = unsafe { lam_tls_write(session.shim, input.as_ptr(), input.len()) };
        match rc {
            n if n >= 0 => Some(n as usize),
            SHIM_WANT => Some(0),
            _ => {
                session.failed = true;
                None
            }
        }
    }

    fn close_notify(&mut self, tls: TlsHandle) {
        let Some(session) = self.session_mut(tls) else {
            return;
        };
        if session.failed {
            return;
        }
        session.write_closed = true;
        unsafe { lam_tls_close_notify(session.shim) };
    }

    fn peer_cert(&mut self, tls: TlsHandle, out: &mut [u8]) -> usize {
        let Some(session) = self.session_mut(tls) else {
            return 0;
        };
        let len = unsafe { lam_tls_peer_cert(session.shim, out.as_mut_ptr(), out.len()) };
        len.max(0) as usize
    }

    fn session_flags(&mut self, tls: TlsHandle) -> i32 {
        let Some(session) = self.session_mut(tls) else {
            return 0;
        };
        let mut flags = if unsafe { lam_tls_dates_skipped(session.shim) } != 0 {
            session_flag::DATES_UNCHECKED
        } else {
            0
        };
        if session.report && session.established {
            flags |= unsafe { lam_tls_report_flags(session.shim) };
        }
        session_flag::REPORT_PRESENT | flags
    }

    fn close(&mut self, tls: TlsHandle) {
        let Some(slot) = self.sessions.get_mut(tls as usize) else {
            return;
        };
        if let Some(session) = slot.take() {
            unsafe {
                lam_tls_close(session.shim);
                drop(Box::from_raw(session.bio));
            }
        }
    }
}
