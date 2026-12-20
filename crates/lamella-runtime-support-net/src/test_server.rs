//! A TLS server for a test harness whose client and server share one image (`tls-test-server`). No board's archive has it:
//! the engine that ships is a client.
//!
//! The server keeps one identity of its own, a certificate that signed itself, and presents it whatever identity the program
//! brings. So a client has to decide about a certificate that nobody vouches for, as it has to with the identities that the
//! harness's programs carry.
//!
//! It takes the post-quantum hybrid first, as many public servers do, so a session in the harness exercises both halves of the
//! client's exchange. Its own half is here ([`Hybrid`]), because the device's key exchange is a client's.
//!
//! It has memory and a stack of its own, so that the network's region and the engine's stack hold what they hold on a board.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::time::Duration;

use lamella_cil_runtime::tls::{
    ClientIdentity, IdentityError, PlainRead, TlsBackend, TlsConfigHandle, TlsHandle, TlsStack, TlsState,
    TlsVersionRange, VerifyMode, session_flag,
};
use lamella_tls_rustls::{Device, RustlsDevice};
use libcrux_ml_kem::mlkem768::{MlKem768PublicKey, portable};
use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, GetRandomFailed, SharedSecret, SupportedKxGroup};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::UnbufferedServerConnection;
use rustls::time_provider::TimeProvider;
use rustls::unbuffered::ConnectionState;
use rustls::version::{TLS12, TLS13};
use rustls::{Error, NamedGroup, PeerMisbehaved, ServerConfig};

use crate::engine_stack::EngineStack;
use crate::records::Records;
use crate::tls_cells;

/// The server's certificate, an ECDSA P-256 one for `localhost` and 127.0.0.1 that signed itself, and its key. They are for
/// this harness alone and protect nothing.
const CERTIFICATE: &[u8] = include_bytes!("test_server/certificate.der");
const KEY: &[u8] = include_bytes!("test_server/key.der");

/// The roots of a client that trusts this server (`tls-test-root`): its certificate, for the issuer that it names.
#[cfg(feature = "tls-test-root")]
pub(crate) fn own_root(issuer: &[u8], index: usize) -> Option<&'static [u8]> {
    let named = !issuer.is_empty() && CERTIFICATE.windows(issuer.len()).any(|part| part == issuer);
    (named && index == 0).then_some(CERTIFICATE)
}

/// The bit that tells a server's session from a client's.
const SERVER: TlsHandle = 1 << 30;

/// How much stack the server's calls have. Its half of the hybrid needs about what the client's needs.
const SERVER_STACK_BYTES: usize = 64 * 1024;

/// The server's memory, or `None` when it has none of its own.
pub(crate) fn memory() -> Option<&'static Records> {
    tls_cells().and_then(|cells| unsafe { (*core::ptr::addr_of!((*cells).server)).as_ref() })
}

/// [`memory`], while the server is at work: every allocation is the server's then.
pub(crate) fn memory_at_work() -> Option<&'static Records> {
    let at_work = tls_cells().is_some_and(|cells| unsafe { core::ptr::addr_of!((*cells).serving).read() });
    if at_work { memory() } else { None }
}

/// Runs `work` with the server's memory for everything it allocates.
fn at_work<T>(work: impl FnOnce() -> T) -> T {
    let set = |at_work: bool| {
        if let Some(cells) = tls_cells() {
            unsafe { core::ptr::addr_of_mut!((*cells).serving).write(at_work) };
        }
    };
    set(true);
    let answer = work();
    set(false);
    answer
}

/// The server's half of the post-quantum hybrid, with the random numbers of the device. The client's share is an ML-KEM-768
/// public key and an X25519 one. The answer is a ciphertext and an X25519 key, and the secret is the two secrets in that order.
#[derive(Debug)]
struct Hybrid(fn(&mut [u8]) -> bool);

impl SupportedKxGroup for Hybrid {
    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        Err(Error::General("a server only answers the hybrid".into()))
    }

    fn start_and_complete(&self, share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let refused = || Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);
        let (kem, x25519) = share.split_at_checked(1184).ok_or_else(refused)?;
        let kem = MlKem768PublicKey::try_from(kem).map_err(|_| refused())?;
        let x25519: [u8; 32] = x25519.try_into().map_err(|_| refused())?;
        let mut drawn = [0; 64];
        if !(self.0)(&mut drawn) {
            return Err(GetRandomFailed.into());
        }
        let (seed, key) = drawn.split_at(32);
        let (ciphertext, kem_secret) = portable::encapsulate(&kem, seed.try_into().map_err(|_| refused())?);
        let key = x25519_dalek::StaticSecret::from(<[u8; 32]>::try_from(key).map_err(|_| refused())?);
        let mut answer = ciphertext.as_slice().to_vec();
        answer.extend_from_slice(x25519_dalek::PublicKey::from(&key).as_bytes());
        let mut secret = kem_secret.to_vec();
        secret.extend_from_slice(key.diffie_hellman(&x25519_dalek::PublicKey::from(x25519)).as_bytes());
        Ok(CompletedKeyExchange { group: self.name(), pub_key: answer, secret: SharedSecret::from(secret) })
    }
}

/// The device's client, with this server beside it.
pub(crate) struct ClientAndServer {
    client: RustlsDevice,
    config: Arc<ServerConfig>,
    sessions: Vec<Option<Session>>,
    stack: EngineStack,
}

impl core::fmt::Debug for ClientAndServer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ClientAndServer")
    }
}

/// A date for the session tickets that the server sends, which no client of this harness comes back with.
#[derive(Debug)]
struct OneDate;

impl TimeProvider for OneDate {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(1)))
    }
}

impl ClientAndServer {
    /// The client with a server beside it, or `None` when the server's identity cannot be used.
    pub(crate) fn new(client: RustlsDevice, device: &'static Device, random: fn(&mut [u8]) -> bool) -> Option<Self> {
        at_work(|| Self::with_server(client, device, random))
    }

    fn with_server(client: RustlsDevice, device: &'static Device, random: fn(&mut [u8]) -> bool) -> Option<Self> {
        let mut provider = device.provider();
        for group in &mut provider.kx_groups {
            if group.name() == NamedGroup::X25519MLKEM768 {
                *group = Box::leak(Box::new(Hybrid(random)));
            }
        }
        let config = ServerConfig::builder_with_details(Arc::new(provider), Arc::new(OneDate))
            .with_protocol_versions(&[&TLS13, &TLS12])
            .ok()?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(CERTIFICATE)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY)),
            )
            .ok()?;
        let layout = Layout::from_size_align(SERVER_STACK_BYTES, 16).ok()?;
        let memory = unsafe { alloc::alloc::alloc(layout) };
        if memory.is_null() {
            return None;
        }
        let stack = unsafe { EngineStack::new(memory, SERVER_STACK_BYTES) };
        Some(ClientAndServer { client, config: Arc::new(config), sessions: Vec::new(), stack })
    }

    /// Runs `work` with the session of `tls`, in the server's memory and on its stack, or answers `error` when there is no such
    /// session.
    fn serve<T>(&mut self, tls: TlsHandle, error: T, work: impl FnOnce(&mut Session) -> T) -> T {
        let Some(session) = self.sessions.get_mut((tls & !SERVER) as usize).and_then(Option::as_mut) else { return error };
        at_work(|| self.stack.run(|| work(session))).unwrap_or(error)
    }
}

/// One connection that the server accepted.
struct Session {
    conn: UnbufferedServerConnection,
    /// What has arrived and is not read yet.
    input: Vec<u8>,
    /// What waits to be sent.
    output: VecDeque<u8>,
    /// What the peer sent, decrypted.
    plain: VecDeque<u8>,
    ended: bool,
    failed: bool,
    closing: bool,
}

impl Session {
    fn state(&self) -> TlsState {
        match () {
            () if self.failed => TlsState::Error,
            () if self.conn.is_handshaking() && self.ended => TlsState::Error,
            () if self.conn.is_handshaking() => TlsState::Handshaking,
            () if self.ended && self.plain.is_empty() => TlsState::Closed,
            () => TlsState::Established,
        }
    }

    /// Reads what has arrived, and encrypts `send` when the session is ready for it. Answers how much of `send` it took.
    fn advance(&mut self, send: &[u8]) -> usize {
        let mut taken = 0;
        loop {
            let status = self.conn.process_tls_records(&mut self.input);
            let mut read = status.discard;
            let mut again = false;
            let mut sent: Option<(Vec<u8>, usize)> = None;
            match status.state {
                Ok(ConnectionState::EncodeTlsData(mut data)) => {
                    let mut buffer = vec![0; 8 * 1024];
                    let length = data.encode(&mut buffer);
                    self.failed |= length.is_err();
                    sent = length.ok().map(|length| (buffer, length));
                    again = sent.is_some();
                }
                Ok(ConnectionState::TransmitTlsData(data)) => {
                    data.done();
                    again = true;
                }
                Ok(ConnectionState::ReadTraffic(mut traffic)) => {
                    while let Some(record) = traffic.next_record() {
                        match record {
                            Ok(record) => {
                                read += record.discard;
                                self.plain.extend(record.payload);
                            }
                            Err(_) => self.failed = true,
                        }
                    }
                    again = !self.failed;
                }
                Ok(ConnectionState::WriteTraffic(mut traffic)) => {
                    let mut buffer = vec![0; send.len() + 256];
                    let length = if !send.is_empty() && taken == 0 {
                        taken = send.len();
                        traffic.encrypt(send, &mut buffer).ok()
                    } else if core::mem::take(&mut self.closing) {
                        traffic.queue_close_notify(&mut buffer).ok()
                    } else {
                        None
                    };
                    sent = length.map(|length| (buffer, length));
                }
                Ok(ConnectionState::BlockedHandshake) => {}
                Ok(ConnectionState::PeerClosed | ConnectionState::Closed) => self.ended = true,
                Ok(_) | Err(_) => self.failed = true,
            }
            self.input.drain(..read);
            if let Some((buffer, length)) = sent {
                self.output.extend(&buffer[..length]);
            }
            if !again {
                break;
            }
        }
        if self.failed {
            self.say_why();
        }
        taken
    }

    /// Queues the alert with which a session that failed tells its peer.
    fn say_why(&mut self) {
        while self.conn.wants_write() {
            let Ok(ConnectionState::EncodeTlsData(mut data)) = self.conn.process_tls_records(&mut []).state else { return };
            let mut buffer = vec![0; 256];
            let Ok(length) = data.encode(&mut buffer) else { return };
            self.output.extend(&buffer[..length]);
        }
    }
}

/// Moves as many bytes as both have room for.
fn take(from: &mut VecDeque<u8>, to: &mut [u8]) -> usize {
    let length = from.len().min(to.len());
    for (slot, byte) in to.iter_mut().zip(from.drain(..length)) {
        *slot = byte;
    }
    length
}

impl TlsBackend for ClientAndServer {
    fn default_stack(&self) -> i32 {
        self.client.default_stack()
    }

    fn client_config(&mut self, stack: TlsStack, verify: VerifyMode, roots: Option<&[u8]>) -> Option<TlsConfigHandle> {
        self.client.client_config(stack, verify, roots)
    }

    fn client_config_with_versions(
        &mut self,
        stack: TlsStack,
        verify: VerifyMode,
        roots: Option<&[u8]>,
        identity: Option<ClientIdentity<'_>>,
        versions: TlsVersionRange,
    ) -> Result<TlsConfigHandle, IdentityError> {
        self.client.client_config_with_versions(stack, verify, roots, identity, versions)
    }

    fn check_identity(&mut self, identity: ClientIdentity<'_>) -> Result<(), IdentityError> {
        self.client.check_identity(identity)
    }

    fn client_new(&mut self, config: TlsConfigHandle, hostname: &str) -> Option<TlsHandle> {
        self.client.client_new(config, hostname)
    }

    fn server_config(&mut self, _stack: TlsStack, _identity: &[u8], _password: &str) -> Option<TlsConfigHandle> {
        Some(0)
    }

    fn server_new(&mut self, _config: TlsConfigHandle) -> Option<TlsHandle> {
        at_work(|| {
            let session = Session {
                conn: UnbufferedServerConnection::new(self.config.clone()).ok()?,
                input: Vec::new(),
                output: VecDeque::new(),
                plain: VecDeque::new(),
                ended: false,
                failed: false,
                closing: false,
            };
            let place = self.sessions.iter().position(Option::is_none).unwrap_or(self.sessions.len());
            match self.sessions.get_mut(place) {
                Some(slot) => *slot = Some(session),
                None => self.sessions.push(Some(session)),
            }
            Some(place as TlsHandle | SERVER)
        })
    }

    fn process(&mut self, tls: TlsHandle) -> TlsState {
        if tls & SERVER == 0 {
            return self.client.process(tls);
        }
        self.serve(tls, TlsState::Error, |session| {
            session.advance(&[]);
            session.state()
        })
    }

    fn wants_write(&mut self, tls: TlsHandle) -> bool {
        if tls & SERVER == 0 {
            return self.client.wants_write(tls);
        }
        self.serve(tls, false, |session| !session.output.is_empty())
    }

    fn write_tls(&mut self, tls: TlsHandle, out: &mut [u8]) -> usize {
        if tls & SERVER == 0 {
            return self.client.write_tls(tls, out);
        }
        self.serve(tls, 0, |session| take(&mut session.output, out))
    }

    fn read_tls(&mut self, tls: TlsHandle, input: &[u8]) -> usize {
        if tls & SERVER == 0 {
            return self.client.read_tls(tls, input);
        }
        self.serve(tls, 0, |session| {
            session.ended |= input.is_empty();
            session.input.extend_from_slice(input);
            input.len()
        })
    }

    fn read_plain(&mut self, tls: TlsHandle, out: &mut [u8]) -> PlainRead {
        if tls & SERVER == 0 {
            return self.client.read_plain(tls, out);
        }
        self.serve(tls, PlainRead::Failed, |session| match () {
            () if !session.plain.is_empty() => PlainRead::Data(take(&mut session.plain, out)),
            () if session.failed => PlainRead::Failed,
            () if session.ended => PlainRead::Closed,
            () => PlainRead::Data(0),
        })
    }

    fn write_plain(&mut self, tls: TlsHandle, input: &[u8]) -> Option<usize> {
        if tls & SERVER == 0 {
            return self.client.write_plain(tls, input);
        }
        self.serve(tls, None, |session| {
            let taken = session.advance(&input[..input.len().min(4096)]);
            (!session.failed).then_some(taken)
        })
    }

    fn peer_cert(&mut self, tls: TlsHandle, out: &mut [u8]) -> usize {
        if tls & SERVER == 0 { self.client.peer_cert(tls, out) } else { 0 }
    }

    fn session_flags(&mut self, tls: TlsHandle) -> i32 {
        if tls & SERVER == 0 { self.client.session_flags(tls) } else { session_flag::REPORT_PRESENT }
    }

    fn peer_alert(&mut self, tls: TlsHandle) -> Option<u8> {
        if tls & SERVER == 0 { self.client.peer_alert(tls) } else { None }
    }

    fn close_notify(&mut self, tls: TlsHandle) {
        if tls & SERVER == 0 {
            return self.client.close_notify(tls);
        }
        self.serve(tls, (), |session| {
            session.closing = true;
            session.advance(&[]);
        });
    }

    fn close(&mut self, tls: TlsHandle) {
        if tls & SERVER == 0 {
            return self.client.close(tls);
        }
        if let Some(slot) = self.sessions.get_mut((tls & !SERVER) as usize) {
            *slot = None;
        }
    }
}

/// The client with this server, as the one engine of the image, or `None` when the server cannot be made.
pub(crate) fn beside(
    client: RustlsDevice,
    device: &'static Device,
    random: fn(&mut [u8]) -> bool,
) -> Option<Box<dyn TlsBackend>> {
    ClientAndServer::new(client, device, random).map(|both| Box::new(both) as Box<dyn TlsBackend>)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use lamella_tls_rustls::ExchangeStack;

    use super::*;
    use crate::tls::*;
    use crate::{RustlsPlatform, install_rustls, remove_tls};

    /// Numbers that differ from call to call, as a session's keys have to.
    fn random(buffer: &mut [u8]) -> bool {
        use std::hash::{BuildHasher, Hasher};
        for chunk in buffer.chunks_mut(8) {
            let drawn = std::collections::hash_map::RandomState::new().build_hasher().finish().to_le_bytes();
            chunk.copy_from_slice(&drawn[..chunk.len()]);
        }
        true
    }

    /// Runs `test` with the rustls engine and this server in a region of 2 MB, on the date `unix_seconds`.
    fn with_engine(unix_seconds: fn() -> u64, test: impl FnOnce()) {
        let _turn = crate::tests::REGION_IN_USE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let region = std::vec![0u128; 128 * 1024].leak();
        unsafe {
            crate::lamella_net_rt_init_ram(region.as_mut_ptr().cast(), 2 * 1024 * 1024);
            let server = std::vec![0u128; 64 * 1024].leak();
            let server = Some((server.as_mut_ptr().cast(), 1024 * 1024));
            assert!(install_rustls(RustlsPlatform { random, unix_seconds, records: None, server }));
        }
        test();
        remove_tls();
    }

    fn client(verify: i32, host: &str) -> i32 {
        let host: Vec<u16> = host.encode_utf16().collect();
        let config = lamella_tls_client_config(lamella_tls_default_stack(), verify, 0);
        assert!(config >= 0);
        unsafe { lamella_tls_client_new(config, host.as_ptr(), host.len() as u32) }
    }

    fn server() -> i32 {
        let config = unsafe { lamella_tls_server_config(2, core::ptr::null(), 0, core::ptr::null(), 0) };
        assert!(config >= 0);
        lamella_tls_server_new(config)
    }

    /// Carries everything that `from` has to send over to `to`, and answers how many bytes it was.
    fn carry(from: i32, to: i32) -> usize {
        let mut wire = [0u8; 700];
        let mut carried = 0;
        while lamella_tls_wants_write(from) == 1 {
            let length = unsafe { lamella_tls_write_tls(from, wire.as_mut_ptr(), wire.len() as u32) };
            assert!(length > 0);
            assert_eq!(unsafe { lamella_tls_read_tls(to, wire.as_ptr(), length as u32) }, length);
            carried += length as usize;
        }
        carried
    }

    /// Both states, once neither side has anything more to say.
    fn settle(client: i32, server: i32) -> (i32, i32) {
        loop {
            let states = (lamella_tls_process(client), lamella_tls_process(server));
            if carry(client, server) + carry(server, client) == 0 {
                return states;
            }
        }
    }

    fn read(session: i32) -> (i32, Vec<u8>) {
        let mut text = [0u8; 64];
        let length = unsafe { lamella_tls_read_plain(session, text.as_mut_ptr(), 64) };
        (length, text[..length.max(0) as usize].to_vec())
    }

    fn write(session: i32, text: &[u8]) {
        assert_eq!(unsafe { lamella_tls_write_plain(session, text.as_ptr(), text.len() as u32) }, text.len() as i32);
    }

    const ESTABLISHED: i32 = 1;
    const CLOSED: i32 = 2;
    const FAILED: i32 = 3;

    /// A moment the day after the server's certificate was made, inside the days it is valid.
    fn today() -> u64 {
        1_797_591_600
    }

    #[cfg(not(feature = "tls-test-root"))]
    #[test]
    fn a_client_talks_to_the_server_and_reports_a_certificate_that_nobody_vouches_for() {
        with_engine(today, || {
            let (client, server) = (client(3, "localhost"), server());
            assert_eq!(settle(client, server), (ESTABLISHED, ESTABLISHED));
            assert_eq!(lamella_tls_session_flags(client), 0b1010, "a report: the chain is not trusted, the name is right");
            let mut certificate = [0u8; 600];
            let length = unsafe { lamella_tls_peer_cert(client, certificate.as_mut_ptr(), 600) };
            assert_eq!(&certificate[..length as usize], super::CERTIFICATE);
            write(client, b"question");
            settle(client, server);
            assert_eq!(read(server), (8, b"question".to_vec()));
            write(server, b"answer");
            settle(client, server);
            assert_eq!(read(client), (6, b"answer".to_vec()));
            lamella_tls_close_notify(client);
            assert_eq!(settle(client, server).1, CLOSED, "the server is told");
            lamella_tls_close(client);
            lamella_tls_close(server);
        });
    }

    /// A large answer comes as several records, which arrive in pieces that end in the middle of one.
    #[test]
    fn a_client_reads_an_answer_of_several_records() {
        with_engine(today, || {
            let (client, server) = (client(3, "localhost"), server());
            assert_eq!(settle(client, server), (ESTABLISHED, ESTABLISHED));
            let sent: Vec<u8> = (0..20_000u32).map(|at| b'A' + (at % 26) as u8).collect();
            let (mut written, mut received) = (0, Vec::new());
            while written < sent.len() {
                let rest = &sent[written..];
                let taken = unsafe { lamella_tls_write_plain(server, rest.as_ptr(), rest.len() as u32) };
                assert!(taken > 0);
                written += taken as usize;
                let mut wire = [0u8; 4096];
                while lamella_tls_wants_write(server) == 1 {
                    let length = unsafe { lamella_tls_write_tls(server, wire.as_mut_ptr(), wire.len() as u32) };
                    assert_eq!(unsafe { lamella_tls_read_tls(client, wire.as_ptr(), length as u32) }, length);
                    assert_eq!(lamella_tls_process(client), ESTABLISHED, "after {length} bytes of the wire");
                }
            }
            let mut piece = [0u8; 256];
            while received.len() < sent.len() {
                let length = unsafe { lamella_tls_read_plain(client, piece.as_mut_ptr(), 256) };
                assert!(length > 0, "{length} after {} bytes", received.len());
                received.extend_from_slice(&piece[..length as usize]);
            }
            assert!(received == sent);
        });
    }

    /// Without a callback the client decides alone, and refuses.
    #[cfg(not(feature = "tls-test-root"))]
    #[test]
    fn a_client_that_decides_alone_refuses_that_certificate() {
        with_engine(today, || {
            let (client, server) = (client(0, "localhost"), server());
            assert_eq!(settle(client, server), (FAILED, FAILED));
        });
    }

    /// The server takes the hybrid, which the client offers first, so both halves of the client's exchange have run.
    #[test]
    fn a_session_uses_the_post_quantum_hybrid() {
        static DEVICE: Device = Device::new(random, ExchangeStack::Caller);
        let mut both = ClientAndServer::new(RustlsDevice::new(&DEVICE, today), &DEVICE, random).expect("the server");
        let config = both.client_config(TlsStack::Rustls, VerifyMode::from_i32(3), None).expect("a configuration");
        let (client, server) = (both.client_new(config, "localhost").expect("a client"), both.server_new(0).expect("a server"));
        let mut wire = [0; 4096];
        while [client, server].map(|side| both.process(side)) != [TlsState::Established, TlsState::Established] {
            for (from, to) in [(client, server), (server, client)] {
                while both.wants_write(from) {
                    let length = both.write_tls(from, &mut wire);
                    assert_eq!(both.read_tls(to, &wire[..length]), length);
                }
            }
        }
        let used = both.serve(server, None, |session| session.conn.negotiated_key_exchange_group().map(|group| group.name()));
        assert_eq!(used, Some(NamedGroup::X25519MLKEM768));
    }

    /// Two sessions at once, each a step at a time, as two threads of a program drive them.
    #[test]
    fn two_sessions_take_turns_on_the_one_engine() {
        with_engine(today, || {
            let pairs = [(client(3, "localhost"), server()), (client(3, "127.0.0.1"), server())];
            loop {
                let mut carried = 0;
                for (client, server) in pairs {
                    lamella_tls_process(client);
                    carried += carry(client, server);
                }
                for (client, server) in pairs {
                    lamella_tls_process(server);
                    carried += carry(server, client);
                }
                if carried == 0 {
                    break;
                }
            }
            for (at, (client, server)) in pairs.into_iter().enumerate() {
                assert_eq!((lamella_tls_process(client), lamella_tls_process(server)), (ESTABLISHED, ESTABLISHED));
                let text = [b'0' + at as u8; 5];
                write(client, &text);
                settle(client, server);
                assert_eq!(read(server), (5, text.to_vec()));
            }
        });
    }

    /// A client that trusts the certificate finds nothing wrong on a day when it is valid, and only then.
    #[cfg(feature = "tls-test-root")]
    #[test]
    fn the_dates_of_a_trusted_certificate_are_checked_by_the_programs_clock() {
        const FLAGS_WITHOUT_A_FINDING: i32 = 0b1000;
        const CHAIN: i32 = 0b0010;
        /// A moment years before the certificate's first day.
        fn too_early() -> u64 {
            1_590_969_600
        }
        for (day, flags) in [(today as fn() -> u64, FLAGS_WITHOUT_A_FINDING), (too_early, FLAGS_WITHOUT_A_FINDING | CHAIN)] {
            with_engine(day, || {
                let (reporting, server) = (client(3, "localhost"), server());
                assert_eq!(settle(reporting, server), (ESTABLISHED, ESTABLISHED));
                assert_eq!(lamella_tls_session_flags(reporting), flags, "at {} s", day());
            });
            with_engine(day, || {
                let state = if flags & CHAIN == 0 { ESTABLISHED } else { FAILED };
                let (alone, server) = (client(0, "localhost"), server());
                assert_eq!(settle(alone, server), (state, state), "with no callback, at {} s", day());
            });
        }
    }

    /// The engine cannot check a certificate's dates before the program has set its clock, and says so in its report.
    #[test]
    fn a_session_before_the_clock_is_set_reports_the_chain_as_not_checked() {
        with_engine(|| 0, || {
            let (client, server) = (client(3, "localhost"), server());
            assert_eq!(settle(client, server), (ESTABLISHED, ESTABLISHED));
            assert_eq!(lamella_tls_session_flags(client) & 0b0011, 0b0011, "dates not checked, chain not trusted");
        });
    }
}
