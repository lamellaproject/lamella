//! Resolve only possible issuers, check chain and name independently,
//! and always require proof of possession of the peer's private key.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{fmt, time::Duration};
use lamella_tls_rustls_crypto::Clock;
use once_cell::race::OnceBox;
use rustls::{
    CertificateError, DigitallySignedStruct, Error, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime},
    time_provider::TimeProvider,
};
use webpki::{EndEntityCert, Error as Invalid, KeyUsage, anchor_from_trusted_cert};

use crate::memory::Memory;

/// Look up the indexed root with the supplied DER issuer Name, including
/// its outer SEQUENCE. Return None when there are no more matching roots.
pub type RootLookup = fn(&[u8], usize) -> Option<&'static [u8]>;

const EPOCH: UnixTime = UnixTime::since_unix_epoch(Duration::ZERO);

#[derive(PartialEq)]
pub(crate) struct Pin {
    der: CertificateDer<'static>,
    ca: bool,
}

impl Pin {
    pub fn parse(der: &CertificateDer<'_>, memory: Memory) -> Option<Self> {
        let ca = Self::is_ca(der)?;
        let der = CertificateDer::from(memory.certificate(der)?);
        Some(Self { der, ca })
    }

    fn is_ca(der: &CertificateDer<'_>) -> Option<bool> {
        let cert = match EndEntityCert::try_from(der) {
            Ok(cert) => cert,
            Err(Invalid::UnsupportedCertVersion) => {
                // A version 1 certificate is accepted only as a trust anchor.
                // Version 3 leaf pins stay on the exact-match path below.
                anchor_from_trusted_cert(der).ok()?;
                return Some(true);
            }
            Err(_) => return None,
        };
        // A leaf pin grants no authority to sign another leaf. Ask webpki
        // for the role at a time within this certificate's own window.
        let role = match leaf_checks(&cert, EPOCH) {
            Err(Invalid::CertNotValidYet { not_before, .. }) => leaf_checks(&cert, not_before),
            result => result,
        };
        match role {
            Err(Invalid::CaUsedAsEndEntity) => Some(true),
            Ok(()) => Some(false),
            _ => None,
        }
    }
}

// For an exact DER pin, trust is a byte comparison. The leaf's validity
// window, constraints and server usage are still checked, and only the
// missing issuer is waived.
fn leaf_checks(cert: &EndEntityCert<'_>, now: UnixTime) -> Result<(), Invalid> {
    match cert.verify_for_usage(&[], &[], &[], now, KeyUsage::server_auth(), None, None) {
        Err(Invalid::UnknownIssuer) => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(Invalid::BadDer),
    }
}

#[derive(PartialEq)]
pub(crate) struct Trust {
    pub pins: Vec<Pin>,
    pub report: bool,
}

pub(crate) struct Findings {
    pub chain_error: bool,
    pub name_error: bool,
    pub dates_unchecked: bool,
    pub leaf: Vec<u8>,
}

pub(crate) struct Verifier {
    pub trust: Arc<Trust>,
    pub lookup: Option<RootLookup>,
    pub algorithms: WebPkiSupportedAlgorithms,
    pub tolerate_dates: bool,
    pub memory: Memory,
    pub findings: OnceBox<Findings>,
    // The most bytes of certificates the server may send, which is the
    // longest handshake message the session's queues have room for.
    pub longest_chain: usize,
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Verifier")
    }
}

#[derive(Debug)]
pub(crate) struct Time {
    pub clock: Clock,
    pub allow_unset: bool,
}

impl TimeProvider for Time {
    fn current_time(&self) -> Option<UnixTime> {
        self.clock
            .current_time()
            .or_else(|| self.allow_unset.then_some(EPOCH))
    }
}

// webpki returns the contents of the Name. The bundle indexes the whole DER.
fn issuer_name(value: &[u8]) -> Result<Vec<u8>, Invalid> {
    let n = u16::try_from(value.len()).map_err(|_| Invalid::BadDer)?;
    let mut out = Vec::with_capacity(value.len() + 4);
    out.push(0x30);
    match n {
        0..=127 => out.push(n as u8),
        128..=255 => out.extend_from_slice(&[0x81, n as u8]),
        _ => {
            out.push(0x82);
            out.extend_from_slice(&n.to_be_bytes());
        }
    }
    out.extend_from_slice(value);
    Ok(out)
}

fn candidates(
    lookup: RootLookup,
    issuer: &[u8],
    roots: &mut Vec<CertificateDer<'static>>,
) -> Result<(), Invalid> {
    let name = issuer_name(issuer)?;
    // Bound the work even if an embedder never ends an enumeration.
    for index in 0..32 {
        let Some(bytes) = lookup(&name, index) else {
            return Ok(());
        };
        let root = CertificateDer::from(bytes);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    Err(Invalid::UnknownIssuer)
}

impl Verifier {
    fn chain(
        &self,
        end: &CertificateDer<'_>,
        cert: &EndEntityCert<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<(), Invalid> {
        let exact = self.trust.pins.iter().any(|p| !p.ca && p.der == *end);
        let mut roots = Vec::new();
        if !exact && self.trust.pins.is_empty() {
            let lookup = self.lookup.ok_or(Invalid::UnknownIssuer)?;
            candidates(lookup, cert.issuer(), &mut roots)?;
            for der in intermediates {
                if let Ok(issuer) = EndEntityCert::try_from(der) {
                    candidates(lookup, issuer.issuer(), &mut roots)?;
                }
            }
        }
        let anchors: Vec<TrustAnchor<'_>> = roots
            .iter()
            .chain(self.trust.pins.iter().filter(|p| p.ca).map(|p| &p.der))
            .filter_map(|der| anchor_from_trusted_cert(der).ok())
            .collect();

        // When dates are explicitly unchecked, still require a complete
        // valid path. Advance only to a supplied notBefore and never skip
        // a signature, usage or constraint error.
        let mut at = if self.tolerate_dates { EPOCH } else { now };
        for _ in 0..=intermediates.len() + 1 {
            let result = if exact {
                leaf_checks(cert, at)
            } else {
                cert.verify_for_usage(
                    self.algorithms.all,
                    &anchors,
                    intermediates,
                    at,
                    KeyUsage::server_auth(),
                    None,
                    None,
                )
                .map(|_| ())
            };
            match result {
                Err(Invalid::CertNotValidYet { not_before, .. })
                    if self.tolerate_dates && not_before > at =>
                {
                    at = not_before;
                }
                other => return other,
            }
        }
        Err(Invalid::UnknownIssuer)
    }
}

fn certificate_error(error: Invalid) -> Error {
    Error::InvalidCertificate(match error {
        Invalid::CertExpired { .. } => CertificateError::Expired,
        Invalid::CertNotValidYet { .. } => CertificateError::NotValidYet,
        Invalid::UnknownIssuer => CertificateError::UnknownIssuer,
        Invalid::CertNotValidForName(_) => CertificateError::NotValidForName,
        Invalid::BadDer | Invalid::BadDerTime => CertificateError::BadEncoding,
        _ => CertificateError::ApplicationVerificationFailure,
    })
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        // A longer chain can still arrive when its records happen to fit the
        // queues. Refuse it before it is checked, because checking it would
        // take more of the engine's own memory than a board keeps for it.
        let chain_bytes = intermediates
            .iter()
            .fold(end.len(), |sum, c| sum.saturating_add(c.len()));
        if chain_bytes > self.longest_chain {
            return Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        let cert = EndEntityCert::try_from(end).map_err(certificate_error)?;
        let chain = self.chain(end, &cert, intermediates, now);
        let subject = cert.verify_is_valid_for_subject_name(name);
        let chain_error = chain.is_err() || (now == EPOCH && !self.tolerate_dates);
        let name_error = subject.is_err();
        if !self.trust.report {
            chain.map_err(certificate_error)?;
            subject.map_err(certificate_error)?;
            if now == EPOCH && !self.tolerate_dates {
                return Err(Error::FailedToGetCurrentTime);
            }
        }
        let findings = Findings {
            chain_error,
            name_error,
            dates_unchecked: self.tolerate_dates || now == EPOCH,
            leaf: self
                .memory
                .certificate(end)
                .ok_or(Error::InvalidCertificate(
                    CertificateError::ApplicationVerificationFailure,
                ))?,
        };
        self.findings.set(Box::new(findings)).map_err(|_| {
            Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
        })?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, sig, &self.algorithms)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, sig, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        // The offer also covers TLS 1.2 handshake signatures and certificate
        // signatures, so it lists PKCS#1 (RFC 8446 section 4.2.3). A TLS 1.3
        // CertificateVerify signed with PKCS#1 is still refused (section 4.4.3).
        self.algorithms.supported_schemes()
    }
}

#[test]
fn issuer_encoding_matches_the_bundled_index() {
    use lamella_tls_roots::{len, root_der, roots_for_issuer};
    assert!(len() > 0);
    for index in 0..len() {
        let bytes = root_der(index).unwrap();
        let der = CertificateDer::from(bytes);
        let anchor = anchor_from_trusted_cert(&der).unwrap();
        let subject = issuer_name(&anchor.subject).unwrap();
        assert!(roots_for_issuer(&subject).any(|entry| entry == bytes));
    }
}
