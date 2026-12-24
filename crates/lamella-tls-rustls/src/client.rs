//! Unbuffered TLS state and byte queues. No interpreter handles or socket
//! operations enter the client.

use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::ops::Range;
use lamella_cil_runtime::tls::{TlsVersion, TlsVersionRange};
use lamella_tls_rustls_crypto::Clock;
use rustls::{
    ClientConfig, Error, HandshakeKind, NamedGroup,
    client::{Resumption, UnbufferedClientConnection},
    crypto::CryptoProvider,
    pki_types::ServerName,
    sign::{CertifiedKey, SingleCertAndKey},
    unbuffered::ConnectionState,
    version::{TLS12, TLS13},
};
use zeroize::Zeroize;

use crate::{
    export::Exporter,
    memory::Memory,
    queues::{FRAGMENT, OUTGOING, RecordQueues},
    trust::{Findings, RootLookup, Time, Trust, Verifier},
};

pub(crate) struct Settings {
    pub versions: TlsVersionRange,
    pub trust: Arc<Trust>,
    pub identity: Option<Arc<CertifiedKey>>,
    pub alpn: Vec<Vec<u8>>,
}

pub(crate) struct Platform {
    pub memory: Memory,
    pub clock: Clock,
    pub lookup: Option<RootLookup>,
    pub crypto: Arc<CryptoProvider>,
    pub queues: RecordQueues,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Handshaking,
    Open,
    Closed,
    Failed,
}

struct Buffers {
    input: Vec<u8>,
    output: Vec<u8>,
    pending: Range<usize>,
    plain: VecDeque<u8>,
    // What input and plain may hold together, which is the size of each.
    incoming: usize,
}

impl Buffers {
    fn new(memory: Memory, queues: RecordQueues) -> Option<Self> {
        let incoming = queues.queue_bytes();
        let input = memory.buffer(incoming)?;
        let mut output = memory.buffer(OUTGOING)?;
        output.resize(OUTGOING, 0);
        Some(Self {
            input,
            output,
            pending: 0..0,
            // Reserve the bounded queue up front so that reading a
            // record never needs to grow a buffer on the private heap.
            plain: VecDeque::from(memory.buffer(incoming)?),
            incoming,
        })
    }

    fn discard(&mut self, count: usize) {
        if count != 0 {
            let remaining = self.input.len() - count;
            self.input.copy_within(count.., 0);
            self.input[remaining..].zeroize();
            self.input.truncate(remaining);
        }
    }
}

impl Drop for Buffers {
    fn drop(&mut self) {
        self.input.zeroize();
        self.output.zeroize();
        let (a, b) = self.plain.as_mut_slices();
        a.zeroize();
        b.zeroize();
    }
}

#[test]
fn record_buffers_hold_their_limits_and_discard_only_consumed_bytes() {
    let memory = Memory {
        select: |_| panic!("buffer allocation must not change the heap selection"),
        allocate: |capacity| Some(Vec::with_capacity(capacity)),
    };
    let mut b = Buffers::new(memory, RecordQueues::LONGEST).unwrap();
    assert_eq!(b.incoming, RecordQueues::LONGEST.queue_bytes());
    assert!(b.input.capacity() >= b.incoming);
    assert!(b.plain.capacity() >= b.incoming);
    assert_eq!(b.output.len(), OUTGOING);
    b.input.extend_from_slice(&[22, 3, 3, 0, 2, 1, 2, 23, 3]);
    b.discard(7);
    assert_eq!(b.input, [23, 3]);
    b.discard(2);
    assert!(b.input.is_empty());
}

#[test]
fn smaller_queues_ask_the_board_for_exactly_their_size() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static ASKED: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let memory = Memory {
        select: |_| panic!("buffer allocation must not change the heap selection"),
        allocate: |capacity| {
            ASKED[NEXT.fetch_add(1, Ordering::Relaxed)].store(capacity, Ordering::Relaxed);
            Some(Vec::with_capacity(capacity))
        },
    };
    let queues = RecordQueues::for_handshake_messages_up_to(16 * 1024);
    let b = Buffers::new(memory, queues).unwrap();
    let asked: [usize; 3] = core::array::from_fn(|i| ASKED[i].load(Ordering::Relaxed));
    assert_eq!(
        asked,
        [queues.queue_bytes(), OUTGOING, queues.queue_bytes()]
    );
    assert_eq!(b.incoming, queues.queue_bytes());
}

pub(crate) struct Client {
    conn: UnbufferedClientConnection,
    verifier: Arc<Verifier>,
    exporter: Arc<Exporter>,
    buffers: Buffers,
    peer_closed: bool,
    transport_eof: bool,
    closing: bool,
    sent_close: bool,
    failed: bool,
    pub alert: Option<u8>,
}

impl Client {
    pub fn new(
        platform: &Platform,
        settings: &Settings,
        versions: TlsVersionRange,
        hostname: &str,
        tolerate_dates: bool,
    ) -> Option<Self> {
        let name = ServerName::try_from(hostname).ok()?.to_owned();
        let memory = platform.memory;
        let tls13 = versions.admits(TlsVersion::Tls13);
        let allowed: &[&rustls::SupportedProtocolVersion] =
            match (versions.admits(TlsVersion::Tls12), tls13) {
                (true, true) => &[&TLS13, &TLS12],
                (true, false) => &[&TLS12],
                (false, true) => &[&TLS13],
                (false, false) => return None,
            };
        let verifier = Arc::new(Verifier {
            memory,
            trust: settings.trust.clone(),
            lookup: platform.lookup,
            algorithms: platform.crypto.signature_verification_algorithms,
            tolerate_dates,
            findings: Default::default(),
            longest_chain: platform.queues.handshake_message_bytes(),
        });
        let time = Time {
            clock: platform.clock,
            allow_unset: tolerate_dates || settings.trust.report,
        };
        let builder = ClientConfig::builder_with_details(platform.crypto.clone(), Arc::new(time))
            .with_protocol_versions(allowed)
            .ok()?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone());
        let mut config = match &settings.identity {
            Some(key) => {
                builder.with_client_cert_resolver(Arc::new(SingleCertAndKey::from(key.clone())))
            }
            None => builder.with_no_client_auth(),
        };
        let exporter = Arc::new(Exporter::default());
        config.key_log = exporter.clone();
        config.alpn_protocols = settings.alpn.clone();
        config.max_fragment_size = Some(FRAGMENT);
        // Each new connection starts with the provider's preferred group
        // and fresh validation, without a previous server's group hint.
        config.resumption = Resumption::disabled();
        let buffers = Buffers::new(memory, platform.queues)?;
        let conn = UnbufferedClientConnection::new(Arc::new(config), name).ok()?;
        Some(Self {
            conn,
            verifier,
            exporter,
            buffers,
            peer_closed: false,
            transport_eof: false,
            closing: false,
            sent_close: false,
            failed: false,
            alert: None,
        })
    }

    fn established(&self) -> bool {
        (!self.failed || !self.buffers.plain.is_empty())
            && !self.conn.is_handshaking()
            && self.verifier.findings.get().is_some()
    }

    pub fn state(&self) -> State {
        // A later record error stops writes immediately. Let the reader
        // take earlier authenticated bytes before it sees that error.
        if self.failed && self.buffers.plain.is_empty() {
            State::Failed
        } else if self.peer_closed && self.buffers.plain.is_empty() {
            State::Closed
        } else if self.transport_eof && self.buffers.plain.is_empty() {
            // Bytes still in the input when the transport ends belong to an
            // incomplete record or handshake message. Check for them only after
            // the reader has taken the earlier authenticated records.
            if self.established() && self.buffers.input.is_empty() {
                State::Closed
            } else {
                State::Failed
            }
        } else if self.established() {
            State::Open
        } else {
            State::Handshaking
        }
    }

    pub fn findings(&self) -> Option<&Findings> {
        self.established()
            .then(|| self.verifier.findings.get())
            .flatten()
    }

    pub fn negotiated(&self) -> Option<(NamedGroup, HandshakeKind)> {
        if !self.established() {
            return None;
        }
        Some((
            self.conn.negotiated_key_exchange_group()?.name(),
            self.conn.handshake_kind()?,
        ))
    }

    pub fn alpn_is(&self, protocol: &[u8]) -> bool {
        self.established() && self.conn.alpn_protocol() == Some(protocol)
    }

    pub fn export(&self, out: &mut [u8], label: &[u8], context: Option<&[u8]>) -> bool {
        // This client retains its TLS 1.3 exporter after peer close
        // until the adapter releases the session handle.
        !self.failed
            && self.established()
            && self
                .conn
                .negotiated_cipher_suite()
                .and_then(|suite| suite.tls13())
                .is_some_and(|suite| self.exporter.derive(suite, out, label, context))
    }

    pub fn feed(&mut self, bytes: &[u8]) -> usize {
        if self.failed || self.transport_eof || self.peer_closed {
            return 0;
        }
        if bytes.is_empty() {
            self.transport_eof = true;
            return 0;
        }
        // Reserve room for all pending input to become plaintext. The
        // supported AEAD suites remove framing and a tag on decryption.
        // A full queue can take more input once the caller reads from it.
        let b = &self.buffers;
        let available = b.incoming - b.input.len() - b.plain.len();
        let n = bytes.len().min(available);
        self.buffers.input.extend_from_slice(&bytes[..n]);
        n
    }

    pub fn wants_write(&self) -> bool {
        !self.buffers.pending.is_empty()
    }

    pub fn drain(&mut self, out: &mut [u8]) -> usize {
        let pending = &mut self.buffers.pending;
        let n = out.len().min(pending.len());
        if n == 0 {
            return 0;
        }
        out[..n].copy_from_slice(&self.buffers.output[pending.start..pending.start + n]);
        pending.start += n;
        if pending.start == pending.end {
            // The seam has taken the whole encoded chunk in wire order.
            // Continue the flight even if the caller only polls wants_write.
            self.process();
        }
        n
    }

    pub fn read(&mut self, out: &mut [u8]) -> Result<Option<usize>, ()> {
        match self.state() {
            State::Failed => return Err(()),
            State::Closed => return Ok(None),
            _ => (),
        }
        let n = out.len().min(self.buffers.plain.len());
        for byte in &mut out[..n] {
            *byte = self.buffers.plain.pop_front().unwrap();
        }
        Ok(Some(n))
    }

    fn truncated(&self) -> bool {
        self.transport_eof && (!self.established() || !self.buffers.input.is_empty())
    }

    // The server's close is no reason to refuse, in either version: see TlsBackend::write_plain.
    pub fn write(&mut self, bytes: &[u8]) -> Option<usize> {
        if self.failed || self.truncated() || self.closing {
            return None;
        }
        if !self.established() {
            return Some(0);
        }
        self.advance(&bytes[..bytes.len().min(FRAGMENT - 5)])
    }

    pub fn close_notify(&mut self) {
        if self.established() && !self.truncated() && !self.closing {
            self.closing = true;
            self.process();
        }
    }

    pub fn process(&mut self) -> State {
        self.advance(&[]);
        let state = self.state();
        self.failed |= state == State::Failed;
        state
    }

    fn advance(&mut self, send: &[u8]) -> Option<usize> {
        if self.failed {
            self.drain_abort_output();
            return None;
        }
        if self.wants_write() {
            return Some(0);
        }
        match self.poll(send) {
            Ok(count) => Some(count),
            Err(error) => {
                if let Error::AlertReceived(alert) = error {
                    self.alert = Some(alert.into());
                }
                self.failed = true;
                self.drain_abort_output();
                None
            }
        }
    }

    // A failed connection can still hold a queued alert. Send pending output
    // in order without consuming more input. After a short write, finish the
    // current chunk before polling again.
    fn drain_abort_output(&mut self) {
        if !self.wants_write()
            && self.conn.wants_write()
            && let Ok(ConnectionState::EncodeTlsData(mut enc)) =
                self.conn.process_tls_records(&mut []).state
            && let Ok(n) = enc.encode(&mut self.buffers.output)
        {
            self.buffers.pending = 0..n;
        }
    }

    fn poll(&mut self, send: &[u8]) -> Result<usize, Error> {
        let b = &mut self.buffers;
        loop {
            let status = self.conn.process_tls_records(&mut b.input);
            let mut discard = status.discard;
            let mut accepted = 0;
            let mut again = false;
            let state = match status.state {
                Ok(state) => state,
                Err(error) => {
                    b.discard(discard);
                    return Err(error);
                }
            };
            match state {
                ConnectionState::EncodeTlsData(mut enc) => {
                    let n = enc.encode(&mut b.output).map_err(|_| Error::EncryptError)?;
                    b.pending = 0..n;
                }
                ConnectionState::TransmitTlsData(batch) => {
                    // No poll runs while an encoded chunk is still pending.
                    batch.done();
                    again = true;
                }
                ConnectionState::ReadTraffic(mut read) => {
                    let record = read.next_record().ok_or(Error::DecryptError)??;
                    discard += record.discard;
                    if b.plain.len() + record.payload.len() > b.incoming {
                        return Err(Error::PeerSentOversizedRecord);
                    }
                    b.plain.extend(record.payload);
                    again = true;
                }
                ConnectionState::BlockedHandshake => {}
                ConnectionState::WriteTraffic(mut write) => {
                    if self.closing && !self.sent_close {
                        let n = write
                            .queue_close_notify(&mut b.output)
                            .map_err(|_| Error::EncryptError)?;
                        b.pending = 0..n;
                        self.sent_close = true;
                    } else if !send.is_empty() {
                        let n = write
                            .encrypt(send, &mut b.output)
                            .map_err(|_| Error::EncryptError)?;
                        b.pending = 0..n;
                        accepted = send.len();
                    }
                }
                ConnectionState::PeerClosed => {
                    self.peer_closed = true;
                    again = (self.closing && !self.sent_close) || !send.is_empty();
                }
                ConnectionState::Closed => self.peer_closed = true,
                _ => return Err(Error::DecryptError),
            }
            b.discard(discard);
            if self.peer_closed && self.conn.is_handshaking() {
                return Err(Error::HandshakeNotComplete);
            }
            if again {
                continue;
            }
            if b.pending.is_empty() && !self.peer_closed && b.input.len() == b.incoming {
                return Err(Error::PeerSentOversizedRecord);
            }
            return Ok(accepted);
        }
    }
}
