//! Translate interpreter handles and policy to the unbuffered client.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::fmt;
use lamella_cil_runtime::tls::{
    ClientIdentity, ClockPolicy, IdentityError, PlainRead, TlsBackend, TlsConfigHandle, TlsHandle,
    TlsStack, TlsState, TlsVersionRange, VerifyMode, session_flag,
};
use lamella_tls_rustls_crypto::Clock;
use rustls::{
    SignatureAlgorithm,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    sign::CertifiedKey,
    time_provider::TimeProvider,
};

use crate::{
    AllocateBuffer, Area, Device, HandshakeKind, NamedGroup, RSA_CLIENT_KEYS, RecordQueues,
    RootLookup, SelectArea,
    client::{Client, Platform, Settings, State},
    memory::Memory,
    trust::{Pin, Trust},
};

/// Device TLS client with an explicit entropy source and wall clock.
/// The stack selector on the device is fixed at build time.
pub struct RustlsDevice {
    platform: Platform,
    clock_policy: ClockPolicy,
    versions: TlsVersionRange,
    configs: Vec<Settings>,
    sessions: Vec<Option<Box<Client>>>,
}

impl fmt::Debug for RustlsDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustlsDevice")
            .field("configs", &self.configs.len())
            .field("sessions", &self.sessions.len())
            .finish()
    }
}

impl RustlsDevice {
    /// Use the ambient heap and require a set clock for certificate trust.
    pub fn new(device: &'static Device, clock: fn() -> u64) -> Self {
        Self::with_allocator(
            device,
            clock,
            |_| Area::Default,
            |capacity| {
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(capacity).ok()?;
                Some(bytes)
            },
        )
    }

    /// Use a private heap for the engine. Request record buffers and
    /// copies of certificate bytes directly from the board.
    pub fn with_allocator(
        device: &'static Device,
        clock: fn() -> u64,
        select: SelectArea,
        allocate: AllocateBuffer,
    ) -> Self {
        let memory = Memory { select, allocate };
        Self {
            platform: Platform {
                memory,
                clock: Clock::new(clock),
                lookup: None,
                crypto: memory.private(|| Arc::new(device.provider())),
                queues: RecordQueues::LONGEST,
            },
            clock_policy: ClockPolicy::Require,
            versions: TlsVersionRange::default(),
            configs: Vec::new(),
            sessions: Vec::new(),
        }
    }

    /// Resolve bundled issuers on demand at verification time.
    pub fn set_system_roots(&mut self, lookup: RootLookup) {
        self.platform.lookup = Some(lookup);
    }

    /// Size the queues of each session started after this call. Without a
    /// call, a session has room for every handshake message that rustls
    /// accepts.
    pub fn set_record_queues(&mut self, queues: RecordQueues) {
        self.platform.queues = queues;
    }

    /// Select how new sessions handle certificate validity windows.
    /// Skipping a window always produces a trust finding.
    pub fn set_clock_policy(&mut self, policy: ClockPolicy) {
        self.clock_policy = policy;
    }

    /// Restrict protocol versions for subsequent configurations and starts.
    pub fn set_version_range(&mut self, versions: TlsVersionRange) {
        self.versions = versions;
    }

    /// The group selected by the peer and whether the handshake took a retry.
    pub fn negotiated(&self, tls: TlsHandle) -> Option<(NamedGroup, HandshakeKind)> {
        self.sessions.get(tls as usize)?.as_ref()?.negotiated()
    }

    fn with_client<T>(&mut self, tls: TlsHandle, f: impl FnOnce(&mut Client) -> T) -> Option<T> {
        let client = self.sessions.get_mut(tls as usize)?.as_deref_mut()?;
        Some(self.platform.memory.private(|| f(client)))
    }

    fn identity(&self, identity: ClientIdentity<'_>) -> Result<Arc<CertifiedKey>, IdentityError> {
        let chain = certificates(identity.chain, |der| {
            webpki::EndEntityCert::try_from(der).ok()?;
            self.platform
                .memory
                .certificate(der)
                .map(CertificateDer::from)
        })
        .ok_or(IdentityError::Certificate)?;
        let key = if identity.key.starts_with(&[0x30]) {
            PrivateKeyDer::try_from(identity.key)
                .map_err(|_| IdentityError::Key)?
                .clone_key()
        } else {
            PrivateKeyDer::from_pem_slice(identity.key).map_err(|_| IdentityError::Key)?
        };
        let key = self
            .platform
            .crypto
            .key_provider
            .load_private_key(key)
            .map_err(|_| IdentityError::Key)?;
        let certified = CertifiedKey::new(chain, key);
        certified
            .keys_match()
            .map_err(|_| IdentityError::Mismatch)?;
        // The key is the certificate's, and this build does not sign with it.
        if !RSA_CLIENT_KEYS && certified.key.algorithm() == SignatureAlgorithm::RSA {
            return Err(IdentityError::RsaKeyRefused);
        }
        Ok(Arc::new(certified))
    }

    fn configure(
        &mut self,
        mode: VerifyMode,
        roots: Option<&[u8]>,
        identity: Option<Arc<CertifiedKey>>,
        alpn: &[&[u8]],
        versions: TlsVersionRange,
    ) -> Option<TlsConfigHandle> {
        let memory = self.platform.memory;
        let versions = self.versions.intersection(versions)?;
        if !valid_alpn(alpn) {
            return None;
        }
        let pins = match mode {
            VerifyMode::AcceptAny => return None,
            VerifyMode::SystemRoots if self.platform.lookup.is_none() => return None,
            VerifyMode::SystemRoots => Vec::new(),
            VerifyMode::Report if roots.is_none() => Vec::new(),
            VerifyMode::PinnedCert | VerifyMode::Report => {
                certificates(roots?, |der| Pin::parse(der, memory))?
            }
        };
        let trust = Trust {
            pins,
            report: mode == VerifyMode::Report,
        };
        // Configuration handles have no release operation. Repeated connects
        // with the same checked identity must not grow the table.
        if let Some(index) = self.configs.iter().position(|c| {
            *c.trust == trust
                && c.versions == versions
                && c.alpn == alpn
                && c.identity.as_ref().map(|i| &i.cert) == identity.as_ref().map(|i| &i.cert)
        }) {
            return Some(index as TlsConfigHandle);
        }
        let handle = i32::try_from(self.configs.len()).ok()?;
        self.configs.push(Settings {
            versions,
            trust: Arc::new(trust),
            identity,
            alpn: alpn.iter().map(|p| p.to_vec()).collect(),
        });
        Some(handle as TlsConfigHandle)
    }
}

fn valid_alpn(protocols: &[&[u8]]) -> bool {
    let mut len = 0;
    for p in protocols {
        if p.is_empty() || p.len() > 255 {
            return false;
        }
        len += p.len() + 1;
        if len > 65533 {
            return false;
        }
    }
    true
}

fn certificates<T>(
    bytes: &[u8],
    mut parse: impl FnMut(&CertificateDer<'_>) -> Option<T>,
) -> Option<Vec<T>> {
    if bytes.starts_with(&[0x30]) {
        return Some(vec![parse(&CertificateDer::from(bytes))?]);
    }
    let mut chain = Vec::new();
    for der in CertificateDer::pem_slice_iter(bytes) {
        chain.push(parse(&der.ok()?)?);
    }
    (!chain.is_empty()).then_some(chain)
}

impl TlsBackend for RustlsDevice {
    // Selector 2 distinguishes device rustls from host rustls in SslStream.
    // Both decode to TlsStack::Rustls at the seam.
    fn default_stack(&self) -> i32 {
        2
    }

    fn client_config(
        &mut self,
        _: TlsStack,
        verify: VerifyMode,
        roots: Option<&[u8]>,
    ) -> Option<TlsConfigHandle> {
        self.client_config_alpn(TlsStack::Rustls, verify, roots, &[])
    }

    fn client_config_alpn(
        &mut self,
        _: TlsStack,
        verify: VerifyMode,
        roots: Option<&[u8]>,
        alpn: &[&[u8]],
    ) -> Option<TlsConfigHandle> {
        self.platform
            .memory
            .private(|| self.configure(verify, roots, None, alpn, self.versions))
    }

    fn client_config_identity(
        &mut self,
        stack: TlsStack,
        verify: VerifyMode,
        roots: Option<&[u8]>,
        identity: ClientIdentity<'_>,
    ) -> Result<TlsConfigHandle, IdentityError> {
        self.client_config_with_versions(stack, verify, roots, Some(identity), self.versions)
    }

    fn client_config_with_versions(
        &mut self,
        _: TlsStack,
        verify: VerifyMode,
        roots: Option<&[u8]>,
        identity: Option<ClientIdentity<'_>>,
        versions: TlsVersionRange,
    ) -> Result<TlsConfigHandle, IdentityError> {
        self.platform.memory.private(|| {
            let key = identity.map(|id| self.identity(id)).transpose()?;
            self.configure(verify, roots, key, &[], versions)
                .ok_or(IdentityError::Configuration)
        })
    }

    fn check_identity(&mut self, identity: ClientIdentity<'_>) -> Result<(), IdentityError> {
        self.platform
            .memory
            .private(|| self.identity(identity).map(|_| ()))
    }

    fn client_new(&mut self, config: TlsConfigHandle, hostname: &str) -> Option<TlsHandle> {
        let settings = self.configs.get(config as usize)?;
        let versions = settings.versions.intersection(self.versions)?;
        let tolerate_dates = match self.clock_policy {
            ClockPolicy::Require => false,
            ClockPolicy::Adaptive => self.platform.clock.current_time().is_none(),
            ClockPolicy::SkipWithWarning => true,
        };
        self.platform.memory.private(|| {
            let client = Box::new(Client::new(
                &self.platform,
                settings,
                versions,
                hostname,
                tolerate_dates,
            )?);
            if let Some(i) = self.sessions.iter().position(Option::is_none) {
                self.sessions[i] = Some(client);
                return Some(i as TlsHandle);
            }
            let index = i32::try_from(self.sessions.len()).ok()?;
            self.sessions.push(Some(client));
            Some(index as TlsHandle)
        })
    }

    fn client_only(&self) -> bool {
        true
    }

    fn server_config(&mut self, _: TlsStack, _: &[u8], _: &str) -> Option<TlsConfigHandle> {
        None
    }

    fn server_new(&mut self, _: TlsConfigHandle) -> Option<TlsHandle> {
        None
    }

    fn process(&mut self, tls: TlsHandle) -> TlsState {
        match self.with_client(tls, Client::process) {
            Some(State::Handshaking) => TlsState::Handshaking,
            Some(State::Open) => TlsState::Established,
            Some(State::Closed) => TlsState::Closed,
            _ => TlsState::Error,
        }
    }

    fn wants_write(&mut self, tls: TlsHandle) -> bool {
        self.with_client(tls, |c| c.wants_write()).unwrap_or(false)
    }

    fn write_tls(&mut self, tls: TlsHandle, out: &mut [u8]) -> usize {
        self.with_client(tls, |c| c.drain(out)).unwrap_or_default()
    }

    fn read_tls(&mut self, tls: TlsHandle, input: &[u8]) -> usize {
        self.with_client(tls, |c| c.feed(input)).unwrap_or_default()
    }

    fn read_plain(&mut self, tls: TlsHandle, out: &mut [u8]) -> PlainRead {
        match self.with_client(tls, |c| c.read(out)) {
            Some(Ok(Some(n))) => PlainRead::Data(n),
            Some(Ok(None)) => PlainRead::Closed,
            _ => PlainRead::Failed,
        }
    }

    fn write_plain(&mut self, tls: TlsHandle, input: &[u8]) -> Option<usize> {
        self.with_client(tls, |c| c.write(input))?
    }

    fn peer_cert(&mut self, tls: TlsHandle, out: &mut [u8]) -> usize {
        self.with_client(tls, |c| {
            let Some(report) = c.findings() else { return 0 };
            let len = report.leaf.len();
            if out.len() >= len {
                out[..len].copy_from_slice(&report.leaf);
            }
            len
        })
        .unwrap_or_default()
    }

    fn session_flags(&mut self, tls: TlsHandle) -> i32 {
        self.with_client(tls, |c| {
            let Some(report) = c.findings() else { return 0 };
            let mut flags = session_flag::REPORT_PRESENT;
            if report.dates_unchecked {
                flags |= session_flag::DATES_UNCHECKED;
            }
            if report.chain_error {
                flags |= session_flag::CHAIN_ERRORS;
            }
            if report.name_error {
                flags |= session_flag::NAME_MISMATCH;
            }
            flags
        })
        .unwrap_or_default()
    }

    fn peer_alert(&mut self, tls: TlsHandle) -> Option<u8> {
        self.with_client(tls, |c| c.alert)?
    }

    fn alpn_is(&mut self, tls: TlsHandle, protocol: &[u8]) -> bool {
        self.with_client(tls, |c| c.alpn_is(protocol))
            .unwrap_or(false)
    }

    fn export_keying_material(
        &mut self,
        tls: TlsHandle,
        out: &mut [u8],
        label: &[u8],
        context: Option<&[u8]>,
    ) -> bool {
        self.with_client(tls, |c| c.export(out, label, context))
            .unwrap_or(false)
    }

    fn close_notify(&mut self, tls: TlsHandle) {
        self.with_client(tls, Client::close_notify);
    }

    fn close(&mut self, tls: TlsHandle) {
        if let Some(slot) = self.sessions.get_mut(tls as usize) {
            self.platform.memory.private(|| *slot = None);
        }
    }
}
