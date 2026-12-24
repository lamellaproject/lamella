//! The host TLS crypto seam: a PURE BYTE-TRANSFORM behind a trait the embedder supplies (host =
//! rustls and/or mbedTLS; a device = mbedTLS C-link). Unlike the socket seam ([`crate::net`]) this
//! seam NEVER does socket I/O and NEVER blocks -- it is a buffer state machine. The managed
//! `SslStream` does ALL socket I/O through the underlying `NetworkStream` (which already parks the
//! green thread on the reactor), and drives this engine by:

use alloc::boxed::Box;

/// A live TLS session the backend hands out: an index into the backend's own table, opaque to the
/// interpreter (it passes the handle back to identify the session).
pub type TlsHandle = u32;

/// A prepared client/server configuration (roots + verify policy, or the server identity) the
/// backend hands out; a session is created from one with [`client_new`](TlsBackend::client_new) /
/// [`server_new`](TlsBackend::server_new).
pub type TlsConfigHandle = u32;

/// The host selects an available engine per configuration. Device firmware
/// uses the engine selected at build time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TlsStack {
    /// The host or device rustls engine.
    Rustls,
    /// The Mbed TLS engine, also available as a host option.
    MbedTls,
}

impl TlsStack {
    /// The managed selector uses `0` for host rustls, `1` for Mbed TLS and
    /// `2` for device rustls. Both rustls selectors and unknown values
    /// decode to [`TlsStack::Rustls`].
    #[must_use]
    pub fn from_i32(value: i32) -> TlsStack {
        match value {
            1 => TlsStack::MbedTls,
            _ => TlsStack::Rustls,
        }
    }
}

/// How a client trusts the server's certificate chain. Hostname (SNI) verification is on except in
/// [`AcceptAny`](VerifyMode::AcceptAny).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VerifyMode {
    /// Use the platform / bundled root store + hostname verification.
    SystemRoots,
    /// Trust exactly the certificate(s) supplied as `roots_pem` (a pinned leaf or CA), plus hostname.
    PinnedCert,
    /// Accept ANY certificate -- TEST ONLY; must be impossible to select in a shipping profile. The
    /// engine checks nothing (no parse, no chain walk); the managed side reports the chain
    /// UNVERIFIED to its validation callback, which makes the trust decision.
    AcceptAny,
    /// Verify chain + hostname like [`SystemRoots`](VerifyMode::SystemRoots) but COMPLETE the
    /// handshake regardless, REPORTING the findings as [`session_flag`] bits -- the
    /// `RemoteCertificateValidationCallback` contract: the callback receives the engine's REAL
    /// policy errors and decides trust. A missing trust source (no registered store) is itself a
    /// finding ([`session_flag::CHAIN_ERRORS`]), never a configuration failure -- a test peer
    /// with a self-signed certificate reaches the callback with the honest report. The handshake
    /// signature is still hard-verified (the peer proves key possession).
    Report,
}

impl VerifyMode {
    /// Decodes the managed verify-mode selector (`0` = system roots, `1` = pinned cert, `2` = accept
    /// any, `3` = verify-and-report); anything else is the safe default (system roots).
    #[must_use]
    pub fn from_i32(value: i32) -> VerifyMode {
        match value {
            1 => VerifyMode::PinnedCert,
            2 => VerifyMode::AcceptAny,
            3 => VerifyMode::Report,
            _ => VerifyMode::SystemRoots,
        }
    }
}

/// How a backend treats certificate validity WINDOWS -- the `surface.net.tls.clock` capability
/// knob. A board without a real advancing clock (no RTC, no seed, no sync yet) cannot check
/// notBefore/notAfter, and a FROZEN clock is worse than none (it silently trusts a certificate
/// that expires after the frozen instant). So the honest choices are: decide from whether the
/// clock is actually set (the default), fail closed, or skip the date check LOUDLY.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ClockPolicy {
    /// The default: resolved PER SESSION, at creation, from whether the backend's wall clock is
    /// SET. Set (an RTC, a seed, or a synced `SystemClock` behind the backend's time source) ->
    /// validity windows are checked in FULL, exactly like [`Require`](ClockPolicy::Require) -- a
    /// board with a trusted clock is never weakened. Never set (the time source reads 0, the
    /// epoch) -> the window is tolerated and RECORDED like
    /// [`SkipWithWarning`](ClockPolicy::SkipWithWarning), so a clockless board can still
    /// bootstrap (the clock ladder's leap-of-faith rung) -- and the first session created AFTER
    /// a sync is full-strength automatically.
    #[default]
    Adaptive,
    /// FORCE full validation: validity windows are checked against the embedder's clock; with no
    /// clock (the epoch) a REQUIRED verify fails closed, loudly -- even clockless. The hardening
    /// override for a deployment that would rather not connect than tolerate an unchecked window.
    Require,
    /// FORCE the date skip (testing / explicit opt-in): the date-window errors (`expired` /
    /// `not yet valid`) are cleared during verification even when a clock is set, while the chain
    /// signatures and hostname are still HARD-checked, and the session RECORDS that dates went
    /// unchecked -- surfaced to managed as a policy-error bit
    /// ([`session_flag::DATES_UNCHECKED`]) so the app is told "certificate dates were not
    /// verified" and decides. NEVER a silent accept.
    SkipWithWarning,
}

impl ClockPolicy {
    /// Decodes the managed clock-policy selector: `1` = force skip-with-warning, `2` = force
    /// require; anything else -- including an unset knob's `0` -- is the adaptive default.
    #[must_use]
    pub fn from_i32(value: i32) -> ClockPolicy {
        match value {
            1 => ClockPolicy::SkipWithWarning,
            2 => ClockPolicy::Require,
            _ => ClockPolicy::Adaptive,
        }
    }
}

/// A TLS protocol version, for the `surface.net.tls.version` pin. Ordered oldest-to-newest so a
/// `min <= max` range is a simple comparison; SSL/3.0 and TLS 1.0/1.1 are deliberately absent (no
/// backend offers them -- the modern-server floor is TLS 1.2).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum TlsVersion {
    /// TLS 1.2.
    Tls12,
    /// TLS 1.3.
    Tls13,
}

impl TlsVersion {
    /// Decodes the managed version selector (`12` = TLS 1.2, `13` = TLS 1.3); anything else is the
    /// safe modern floor (TLS 1.2).
    #[must_use]
    pub fn from_i32(value: i32) -> TlsVersion {
        match value {
            13 => TlsVersion::Tls13,
            _ => TlsVersion::Tls12,
        }
    }
}

/// The allowed TLS protocol-version window -- the `surface.net.tls.version` capability knob. The
/// firmware/host sets it to HARDEN which versions the backend will negotiate; a backend clamps it to
/// what it actually supports (and fails a configuration loudly when the pin demands a version it
/// cannot provide, such as TLS 1.3 on the Mbed TLS device engine). The default admits
/// the whole modern range (TLS 1.2 through 1.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TlsVersionRange {
    /// The oldest version the backend may negotiate.
    pub min: TlsVersion,
    /// The newest version the backend may negotiate.
    pub max: TlsVersion,
}

impl Default for TlsVersionRange {
    fn default() -> TlsVersionRange {
        TlsVersionRange { min: TlsVersion::Tls12, max: TlsVersion::Tls13 }
    }
}

impl TlsVersionRange {
    /// This decoder selects the default range for a zero mask. For any
    /// other mask it enables only versions whose complete flag is present.
    /// It rejects a nonzero mask that enables no supported version.
    #[must_use]
    pub fn from_ssl_protocols(mask: i32) -> Option<Self> {
        const TLS12: i32 = 3072;
        const TLS13: i32 = 12288;
        match (mask & TLS12 == TLS12, mask & TLS13 == TLS13) {
            (true, true) => Some(Self::default()),
            (true, false) => Some(Self::only(TlsVersion::Tls12)),
            (false, true) => Some(Self::only(TlsVersion::Tls13)),
            (false, false) if mask == 0 => Some(Self::default()),
            _ => None,
        }
    }

    /// Restrict a request to the versions also permitted by the embedder.
    #[must_use]
    pub fn intersection(self, other: Self) -> Option<Self> {
        let range = Self { min: self.min.max(other.min), max: self.max.min(other.max) };
        range.is_valid().then_some(range)
    }

    /// A range admitting exactly one version.
    #[must_use]
    pub fn only(version: TlsVersion) -> TlsVersionRange {
        TlsVersionRange { min: version, max: version }
    }

    /// Whether the range is well-formed (`min <= max`) and thus admits at least one version.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.min <= self.max
    }

    /// Whether `version` falls within the range.
    #[must_use]
    pub fn admits(self, version: TlsVersion) -> bool {
        self.min <= version && version <= self.max
    }
}

/// Post-handshake session flags a backend reports through [`TlsBackend::session_flags`]. Each is a
/// bit the managed `SslStream` reads once the handshake completes, to surface trust caveats the
/// engine tolerated (rather than rejected) under a capability knob.
pub mod session_flag {
    /// The peer certificate's validity DATES were not verified -- the
    /// [`super::ClockPolicy::SkipWithWarning`] force, or the default
    /// [`super::ClockPolicy::Adaptive`] while the clock was never set, cleared an `expired` /
    /// `not yet valid` error the clockless board could not check. The chain signatures and
    /// hostname WERE verified; only the window was skipped. Managed maps this to a
    /// `RemoteCertificateChainErrors` policy error so a validation callback (or the app) decides.
    pub const DATES_UNCHECKED: i32 = 1 << 0;
    /// [`super::VerifyMode::Report`] found the chain UNTRUSTWORTHY (untrusted or missing
    /// issuer, a bad signature, a date failure under a real clock, no usable trust source) --
    /// or could not verify it at all. Managed maps this to `RemoteCertificateChainErrors`; the
    /// validation callback decides trust.
    pub const CHAIN_ERRORS: i32 = 1 << 1;
    /// [`super::VerifyMode::Report`] found the peer certificate valid for some name(s) but NOT
    /// the requested hostname. Managed maps this to `RemoteCertificateNameMismatch`.
    pub const NAME_MISMATCH: i32 = 1 << 2;
    /// This integer IS a trust report the engine produced -- as opposed to the absence of one.
    ///
    /// Every other bit is a FINDING, so their absence reads as "nothing to flag", and a clean
    /// handshake therefore has to be representable as a value with no findings set. That makes plain
    /// `0` ambiguous in the one direction that matters: it is equally "the engine checked and found
    /// nothing" and "no engine answered at all". The managed `SslStream` cannot tell those apart, and
    /// the unsafe reading is the one it would take -- `SslPolicyErrors.None`, which skips the
    /// no-callback path's fail-closed throw and hands a validation callback a clean bill for a
    /// certificate nobody inspected.
    ///
    /// A backend that produces a report sets this bit even when the report is empty; managed treats
    /// its ABSENCE as `RemoteCertificateChainErrors`, because a build that cannot obtain a trust
    /// report must not claim the chain was checked. The seam this defends is
    /// `TlsNative::SessionFlags`, whose `[RuntimeProvided]` placeholder answers `0` when the
    /// intrinsic is compiled out -- so the failure is fail-CLOSED rather than fail-open.
    pub const REPORT_PRESENT: i32 = 1 << 3;
}

/// A client's own identity for mutual TLS: the certificate chain it presents when a server asks for
/// one, and the private key that proves it holds the leaf. A server that authenticates its clients
/// by certificate, as cloud IoT services do for their X.509 devices, refuses a client without one.
#[derive(Clone, Copy, Debug)]
pub struct ClientIdentity<'a> {
    /// The certificate chain, leaf first: PEM text holding one or more `CERTIFICATE` blocks, or one
    /// DER certificate.
    pub chain: &'a [u8],
    /// The leaf's private key: PEM text (a `PRIVATE KEY`, `RSA PRIVATE KEY` or `EC PRIVATE KEY`
    /// block), or DER in one of those three encodings (PKCS#8, PKCS#1, SEC1). An encrypted key is
    /// not read: nothing here takes a password.
    pub key: &'a [u8],
}

/// Why a [`ClientIdentity`] could not be used. Each case is a different thing for the program to
/// fix, so each is reported by name rather than folded into one failure.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IdentityError {
    /// This engine cannot present a client certificate at all.
    Unsupported,
    /// The certificate chain could not be read.
    Certificate,
    /// The private key could not be read.
    Key,
    /// The private key is not the one whose public half the leaf certificate carries.
    Mismatch,
    /// The pair is good, but its key is an RSA key, and this engine was built without RSA client
    /// keys. The device's rustls engine answers this unless it is built with them.
    RsaKeyRefused,
    /// The identity was usable, and the rest of the configuration failed, for a reason
    /// [`TlsBackend::client_config`] refuses too (no entropy source, an unusable root, a version
    /// pin the engine cannot meet).
    Configuration,
}

/// The state of a TLS session as the pump advances it. The managed side maps these to the integers
/// `0..=3` so the seam crosses as a plain `int`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TlsState {
    /// The handshake is still in progress -- keep pumping (flush `wants_write`, feed more ciphertext).
    Handshaking,
    /// The handshake completed -- application data can flow.
    Established,
    /// The handshake completed and there is no more plaintext to read.
    /// A close before authentication must never report this state.
    Closed,
    /// The session failed (a handshake/alert/protocol error) -- the managed side throws.
    Error,
}

impl TlsState {
    /// The integer the seam crosses as (mirrored by the managed `SslStream` pump).
    #[must_use]
    pub fn as_i32(self) -> i32 {
        match self {
            TlsState::Handshaking => 0,
            TlsState::Established => 1,
            TlsState::Closed => 2,
            TlsState::Error => 3,
        }
    }
}

/// What a read of decrypted application data found ([`TlsBackend::read_plain`]).
///
/// A transport EOF at a record boundary ends the data. Without a close
/// alert it cannot prove that the peer sent no more records
/// (RFC 8446 section 6.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlainRead {
    /// This many plaintext bytes were read. `0` means none are available yet: pump, and feed more
    /// ciphertext.
    Data(usize),
    /// No more plaintext follows a close alert or a record-boundary EOF.
    Closed,
    /// The session failed -- a fatal alert, a record that did not authenticate, a protocol error.
    /// Nothing more can be read.
    Failed,
}

/// Track framing when a buffered TLS library consumes incomplete records.
/// Only the library validates records. The header length field tells us
/// whether EOF cut a record short (RFC 8446 section 5.1, RFC 5246 section 6.2.1).
#[derive(Default)]
pub struct TlsRecordInput {
    header: [u8; 5],
    filled: usize,
    remaining: usize,
    eof: bool,
}

impl TlsRecordInput {
    /// Account for accepted ciphertext. An empty slice signals transport EOF.
    pub fn received(&mut self, mut bytes: &[u8]) {
        if bytes.is_empty() {
            self.eof = true;
        }
        while !bytes.is_empty() {
            if self.remaining == 0 {
                let take = (self.header.len() - self.filled).min(bytes.len());
                self.header[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
                self.filled += take;
                bytes = &bytes[take..];
                if self.filled == self.header.len() {
                    self.remaining = u16::from_be_bytes([self.header[3], self.header[4]]) as usize;
                    self.filled = 0;
                }
            } else {
                let take = self.remaining.min(bytes.len());
                self.remaining -= take;
                bytes = &bytes[take..];
            }
        }
    }

    /// Whether the transport has ended, even if plaintext is still buffered.
    #[must_use]
    pub fn eof(&self) -> bool {
        self.eof
    }

    /// The read result once the library has drained all authenticated data
    /// and needs more input. An unfinished handshake always requires input.
    #[must_use]
    pub fn needs_input(&self, handshaking: bool) -> PlainRead {
        if !self.eof {
            PlainRead::Data(0)
        } else if handshaking || self.filled != 0 || self.remaining != 0 {
            PlainRead::Failed
        } else {
            PlainRead::Closed
        }
    }
}

/// The TLS crypto seam. `Debug` is a supertrait so the [`crate::interp::Vm`] -- which holds an
/// `Option<Box<dyn TlsBackend>>` -- still derives `Debug`. Every method is a pure buffer transform;
/// none touches a socket or blocks.
pub trait TlsBackend: core::fmt::Debug {
    /// The stack for `SslStream` is `0` for host rustls, `1` for Mbed TLS
    /// or `2` for device rustls. The host returns its runtime choice.
    /// A device returns its compiled-in stack.
    fn default_stack(&self) -> i32 {
        0
    }

    /// Builds a CLIENT configuration: which engine, how to trust the peer, and (for
    /// [`VerifyMode::PinnedCert`]) the trusted roots as PEM. Returns a config handle, or `None` if
    /// the configuration is invalid (bad PEM, unsupported stack).
    fn client_config(
        &mut self,
        stack: TlsStack,
        verify: VerifyMode,
        roots_pem: Option<&[u8]>,
    ) -> Option<TlsConfigHandle>;

    /// Build one client configuration within the requested versions and
    /// the engine's policy. Backends without version selection must refuse
    /// a narrower request. It must never change the policy of another call.
    fn client_config_with_versions(
        &mut self,
        stack: TlsStack,
        verify: VerifyMode,
        roots_pem: Option<&[u8]>,
        identity: Option<ClientIdentity<'_>>,
        versions: TlsVersionRange,
    ) -> Result<TlsConfigHandle, IdentityError> {
        if versions != TlsVersionRange::default() {
            return Err(IdentityError::Configuration);
        }
        match identity {
            Some(id) => self.client_config_identity(stack, verify, roots_pem, id),
            None => self.client_config(stack, verify, roots_pem).ok_or(IdentityError::Configuration),
        }
    }

    /// Whether this backend refuses server mode regardless of the identity.
    fn client_only(&self) -> bool {
        false
    }

    /// Builds a SERVER configuration from an identity (a PKCS#12 / PFX blob carrying the certificate
    /// chain + private key, with `password`). Returns a config handle, or `None` if the identity
    /// cannot be loaded.
    fn server_config(
        &mut self,
        stack: TlsStack,
        identity_pfx: &[u8],
        password: &str,
    ) -> Option<TlsConfigHandle>;

    /// Starts a client session from a client config, using `hostname` for SNI + hostname
    /// verification. Returns the session handle, or `None`.
    fn client_new(&mut self, config: TlsConfigHandle, hostname: &str) -> Option<TlsHandle>;

    /// Starts a server session from a server config. Returns the session handle, or `None`.
    fn server_new(&mut self, config: TlsConfigHandle) -> Option<TlsHandle>;

    /// Advances the session state machine over whatever ciphertext has been fed so far (a handshake
    /// step, an alert, application records). Pure -- no I/O.
    fn process(&mut self, tls: TlsHandle) -> TlsState;

    /// Whether the session has outgoing ciphertext queued to send over the socket.
    fn wants_write(&mut self, tls: TlsHandle) -> bool;

    /// Drains queued outgoing ciphertext into `out`, returning the number of bytes written (`0` when
    /// nothing is queued or `out` is empty). The managed side sends these over the socket.
    fn write_tls(&mut self, tls: TlsHandle, out: &mut [u8]) -> usize;

    /// Feeds ciphertext received from the socket, returning how many bytes were consumed (the engine
    /// may buffer less than offered; the managed side re-offers the remainder).
    /// An empty input signals transport EOF. Deliver remaining authenticated
    /// plaintext, then report a closed read at a record boundary or a failure
    /// if a record or the handshake is incomplete.
    fn read_tls(&mut self, tls: TlsHandle, input: &[u8]) -> usize;

    /// Reads decrypted application data into `out`: see [`PlainRead`]. A session that has failed
    /// answers [`PlainRead::Failed`] from then on, never [`PlainRead::Closed`].
    fn read_plain(&mut self, tls: TlsHandle, out: &mut [u8]) -> PlainRead;

    /// Queues application data to encrypt, returning how many bytes were accepted (`0` when the
    /// engine can take none right now), or `None` when the session has failed or this side has
    /// closed it with [`close_notify`](TlsBackend::close_notify). The managed side then drains the
    /// resulting ciphertext via [`wants_write`](TlsBackend::wants_write) +
    /// [`write_tls`](TlsBackend::write_tls).
    ///
    /// The peer's close is no reason to refuse. It ends what the peer sends, and this side sends
    /// until its own close, in TLS 1.2 as in TLS 1.3. For TLS 1.2 this departs from RFC 5246
    /// section 7.2.1, which has a side discard what it still has to send. `SslStream` in .NET
    /// sends it.
    fn write_plain(&mut self, tls: TlsHandle, input: &[u8]) -> Option<usize>;

    /// Writes the peer's end-entity certificate (DER) into `out`, returning its full DER length. When
    /// the certificate does not fit, nothing is written and the caller re-calls with a larger buffer;
    /// `0` means no peer certificate is available. Used to drive the managed validation callback.
    fn peer_cert(&mut self, tls: TlsHandle, out: &mut [u8]) -> usize;

    /// The post-handshake [`session_flag`] bits for the session: trust caveats the engine TOLERATED
    /// under a capability knob (rather than rejecting), which the managed side surfaces.
    ///
    /// A backend that answers at all MUST set [`session_flag::REPORT_PRESENT`], including when it has
    /// nothing to flag -- managed reads its absence as "no trust report was obtainable" and fails
    /// closed. So a clean handshake is `REPORT_PRESENT`, not `0`; plain `0` is reserved for "no
    /// report", which is what an unsynthesized `TlsNative::SessionFlags` placeholder answers.
    /// Defaults to a clean report for a backend with no such tolerances.
    fn session_flags(&mut self, _tls: TlsHandle) -> i32 {
        session_flag::REPORT_PRESENT
    }

    /// Like [`TlsBackend::client_config`], but the client PRESENTS `identity` when the server asks
    /// for a certificate. The engine checks that the key belongs to the leaf before it stores
    /// anything, so a mismatched pair is refused here rather than at the server.
    ///
    /// The default is [`IdentityError::Unsupported`]: an engine that cannot present a client
    /// certificate says so at configuration, rather than handshaking without one and leaving the
    /// server to refuse.
    fn client_config_identity(
        &mut self,
        _stack: TlsStack,
        _verify: VerifyMode,
        _roots_pem: Option<&[u8]>,
        _identity: ClientIdentity<'_>,
    ) -> Result<TlsConfigHandle, IdentityError> {
        Err(IdentityError::Unsupported)
    }

    /// Whether `identity` could be presented: the chain and the key both read, the key is the
    /// leaf's, and the engine signs with its kind of key. Nothing is stored. This answers
    /// `X509Certificate2.CreateFromPem`, which refuses a mismatched pair when the certificate is
    /// made, as .NET does. [`IdentityError::RsaKeyRefused`] is no fault in the pair, so the
    /// certificate is made, and the refusal comes when a client authenticates with it.
    ///
    /// The default is [`IdentityError::Unsupported`], which the managed caller reads as "not
    /// checked here" rather than as a verdict on the pair.
    fn check_identity(&mut self, _identity: ClientIdentity<'_>) -> Result<(), IdentityError> {
        Err(IdentityError::Unsupported)
    }

    /// The description byte of the fatal alert the peer sent that ended the session (RFC 5246 7.2:
    /// `48` is unknown_ca, `116` certificate_required), or `None` when the peer sent none -- the
    /// session failed on this side, or has not failed. A server refuses a client certificate this
    /// way, so the alert is what names the refusal.
    fn peer_alert(&mut self, _tls: TlsHandle) -> Option<u8> {
        None
    }

    /// Like [`TlsBackend::client_config`] but the configuration OFFERS `alpn` (each entry one
    /// protocol name, e.g. `b"ntske/1"`) in the handshake's ALPN extension. Default: `None` --
    /// "this backend cannot offer ALPN" -- so a protocol that REQUIRES ALPN (RFC 8915 NTS-KE)
    /// fails loudly at configuration on a backend without it, rather than handshaking degraded.
    fn client_config_alpn(
        &mut self,
        _stack: TlsStack,
        _verify: VerifyMode,
        _roots_pem: Option<&[u8]>,
        _alpn: &[&[u8]],
    ) -> Option<TlsConfigHandle> {
        None
    }

    /// Like [`TlsBackend::server_config`] but the configuration ACCEPTS the given ALPN protocols
    /// (the conformance tests' NTS-KE-shaped server; a backend without ALPN keeps the `None`
    /// default).
    fn server_config_alpn(
        &mut self,
        _stack: TlsStack,
        _identity_pfx: &[u8],
        _password: &str,
        _alpn: &[&[u8]],
    ) -> Option<TlsConfigHandle> {
        None
    }

    /// Whether the established session negotiated exactly `protocol` via ALPN -- the RFC 8915
    /// "the client MUST verify ntske/1 was selected" check. `false` when nothing was negotiated,
    /// a different protocol won, or the backend does not track ALPN.
    fn alpn_is(&mut self, _tls: TlsHandle, _protocol: &[u8]) -> bool {
        false
    }

    /// RFC 5705 / RFC 8446 keying-material export: fills `out` from the established session's
    /// secrets under `label` + `context`. The bytes stay RUNTIME-side -- the managed tier only
    /// ever receives a native key HANDLE minted from them (the `Vm` native-key store), so
    /// exported keys never appear in managed values. `false` = not established, or the backend
    /// cannot export (the caller fails loudly rather than proceed unkeyed).
    fn export_keying_material(
        &mut self,
        _tls: TlsHandle,
        _out: &mut [u8],
        _label: &[u8],
        _context: Option<&[u8]>,
    ) -> bool {
        false
    }

    /// Queues close-notify for the peer, without releasing the session, so the managed side can
    /// drain it through [`write_tls`](TlsBackend::write_tls) before [`close`](TlsBackend::close).
    /// Defaults to nothing, for an engine that cannot send one.
    fn close_notify(&mut self, _tls: TlsHandle) {}

    /// Closes a session and releases its handle. Ciphertext still queued is dropped with it, so a
    /// close-notify the peer should see goes through [`close_notify`](TlsBackend::close_notify)
    /// and is drained first.
    fn close(&mut self, tls: TlsHandle);
}

/// A boxed TLS backend, as the [`crate::interp::Vm`] stores it.
pub type BoxedTlsBackend = Box<dyn TlsBackend>;
