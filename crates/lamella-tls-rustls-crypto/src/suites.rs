//! TLS record protection and transcript primitives.

use aes_gcm::{
    Aes128Gcm, Aes256Gcm,
    aead::{
        AeadInPlace, KeyInit,
        consts::{U12, U16},
    },
};
use alloc::boxed::Box;
use chacha20poly1305::ChaCha20Poly1305;
use core::marker::PhantomData;
use hmac::{Hmac, Mac};
use rustls::{
    CipherSuite, ConnectionTrafficSecrets, ContentType, Error, ProtocolVersion, SignatureScheme,
    SupportedCipherSuite, Tls12CipherSuite, Tls13CipherSuite,
    crypto::{
        CipherSuiteCommon, KeyExchangeAlgorithm, cipher::*, hash, hmac as tls_hmac,
        tls12::PrfUsingHmac, tls13::HkdfUsingHmac,
    },
};
use sha2::{Digest, Sha256, Sha384};

macro_rules! suite {
    ($name:ident, $hash:ident, $aead:ty, $limit:expr) => {
        SupportedCipherSuite::Tls13(&Tls13CipherSuite {
            common: CipherSuiteCommon {
                suite: CipherSuite::$name,
                hash_provider: &Sha::$hash,
                confidentiality_limit: $limit,
            },
            hkdf_provider: &HkdfUsingHmac(&Sha::$hash),
            aead_alg: &Algorithm::<$aead>(PhantomData),
            quic: None,
        })
    };
}

const ECDSA: &[SignatureScheme] = &[
    SignatureScheme::ECDSA_NISTP256_SHA256,
    SignatureScheme::ECDSA_NISTP384_SHA384,
    SignatureScheme::ED25519,
];
pub(super) const RSA: &[SignatureScheme] = &[
    SignatureScheme::RSA_PSS_SHA256,
    SignatureScheme::RSA_PSS_SHA384,
    SignatureScheme::RSA_PSS_SHA512,
    SignatureScheme::RSA_PKCS1_SHA256,
    SignatureScheme::RSA_PKCS1_SHA384,
    SignatureScheme::RSA_PKCS1_SHA512,
];

// A TLS 1.2 suite states no limit on the records that one key protects. TLS 1.2 changes its key
// only in a new handshake, which rustls does not do, so at a limit rustls would close the
// connection. RFC 9325 section 4.4 recommends a limit for AES-GCM and does not require one.
macro_rules! suite12 {
    ($name:ident, $sign:ident, $hash:ident, $aead:ty, $explicit:expr) => {
        SupportedCipherSuite::Tls12(&Tls12CipherSuite {
            common: CipherSuiteCommon {
                suite: CipherSuite::$name,
                hash_provider: &Sha::$hash,
                confidentiality_limit: u64::MAX,
            },
            kx: KeyExchangeAlgorithm::ECDHE,
            sign: $sign,
            prf_provider: &PrfUsingHmac(&Sha::$hash),
            aead_alg: &Tls12Algorithm::<$aead, $explicit>(PhantomData),
        })
    };
}

pub(super) const SUITES: &[SupportedCipherSuite] = &[
    suite!(TLS13_AES_128_GCM_SHA256, Sha256, Aes128Gcm, 1 << 24),
    suite!(TLS13_AES_256_GCM_SHA384, Sha384, Aes256Gcm, 1 << 24),
    suite!(
        TLS13_CHACHA20_POLY1305_SHA256,
        Sha256,
        ChaCha20Poly1305,
        u64::MAX
    ),
    suite12!(
        TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        ECDSA,
        Sha256,
        Aes128Gcm,
        8
    ),
    suite12!(
        TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        RSA,
        Sha256,
        Aes128Gcm,
        8
    ),
    suite12!(
        TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        ECDSA,
        Sha384,
        Aes256Gcm,
        8
    ),
    suite12!(
        TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        RSA,
        Sha384,
        Aes256Gcm,
        8
    ),
    suite12!(
        TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        ECDSA,
        Sha256,
        ChaCha20Poly1305,
        0
    ),
    suite12!(
        TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        RSA,
        Sha256,
        ChaCha20Poly1305,
        0
    ),
];

enum Sha {
    Sha256,
    Sha384,
}

impl hash::Hash for Sha {
    fn start(&self) -> Box<dyn hash::Context> {
        match self {
            Self::Sha256 => Box::new(Transcript(Sha256::new())),
            Self::Sha384 => Box::new(Transcript(Sha384::new())),
        }
    }

    fn hash(&self, data: &[u8]) -> hash::Output {
        match self {
            Self::Sha256 => hash::Output::new(&Sha256::digest(data)),
            Self::Sha384 => hash::Output::new(&Sha384::digest(data)),
        }
    }

    fn output_len(&self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
        }
    }

    fn algorithm(&self) -> hash::HashAlgorithm {
        match self {
            Self::Sha256 => hash::HashAlgorithm::SHA256,
            Self::Sha384 => hash::HashAlgorithm::SHA384,
        }
    }
}

struct Transcript<D>(D);

impl<D: Digest + Clone + Send + Sync + 'static> hash::Context for Transcript<D> {
    fn fork_finish(&self) -> hash::Output {
        hash::Output::new(&self.0.clone().finalize())
    }

    fn fork(&self) -> Box<dyn hash::Context> {
        Box::new(Self(self.0.clone()))
    }

    fn finish(self: Box<Self>) -> hash::Output {
        hash::Output::new(&self.0.finalize())
    }

    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }
}

impl tls_hmac::Hmac for Sha {
    fn with_key(&self, key: &[u8]) -> Box<dyn tls_hmac::Key> {
        // HMAC takes a key of any length (RFC 2104 section 2), so the unwraps
        // cannot fail.
        match self {
            Self::Sha256 => Box::new(Auth(<Hmac<Sha256> as Mac>::new_from_slice(key).unwrap())),
            Self::Sha384 => Box::new(Auth(<Hmac<Sha384> as Mac>::new_from_slice(key).unwrap())),
        }
    }

    fn hash_output_len(&self) -> usize {
        hash::Hash::output_len(self)
    }
}

struct Auth<M>(M);

impl<M: Mac + Clone + Send + Sync> tls_hmac::Key for Auth<M> {
    fn sign_concat(&self, first: &[u8], middle: &[&[u8]], last: &[u8]) -> tls_hmac::Tag {
        let mut mac = self.0.clone();
        mac.update(first);
        for part in middle {
            mac.update(part);
        }
        mac.update(last);
        tls_hmac::Tag::new(&mac.finalize().into_bytes())
    }

    fn tag_len(&self) -> usize {
        M::output_size()
    }
}

struct Algorithm<A>(PhantomData<A>);
struct Record<A>(A, Iv);

impl<A> Tls13AeadAlgorithm for Algorithm<A>
where
    A: KeyInit + AeadInPlace<NonceSize = U12, TagSize = U16> + Send + Sync + 'static,
{
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        // Each traffic key has key_len() bytes, so new_from_slice cannot fail
        // in either direction.
        Box::new(Record(A::new_from_slice(key.as_ref()).unwrap(), iv))
    }

    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        Box::new(Record(A::new_from_slice(key.as_ref()).unwrap(), iv))
    }

    fn key_len(&self) -> usize {
        A::key_size()
    }

    fn extract_keys(
        &self,
        _: AeadKey,
        _: Iv,
    ) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Err(UnsupportedOperationError)
    }
}

impl<A: AeadInPlace<NonceSize = U12, TagSize = U16> + Send + Sync> MessageEncrypter for Record<A> {
    fn encrypted_payload_len(&self, n: usize) -> usize {
        n + 1 + 16
    }

    fn encrypt(
        &mut self,
        msg: OutboundPlainMessage<'_>,
        seq: u64,
    ) -> Result<OutboundOpaqueMessage, Error> {
        let len = self.encrypted_payload_len(msg.payload.len());
        let mut body = PrefixedPayload::with_capacity(len);
        body.extend_from_chunks(&msg.payload);
        body.extend_from_slice(&[msg.typ.into()]);
        let nonce = Nonce::new(&self.1, seq);
        let tag = self
            .0
            .encrypt_in_place_detached((&nonce.0).into(), &make_tls13_aad(len), body.as_mut())
            .map_err(|_| Error::EncryptError)?;
        body.extend_from_slice(&tag);
        Ok(OutboundOpaqueMessage::new(
            ContentType::ApplicationData,
            ProtocolVersion::TLSv1_2,
            body,
        ))
    }
}

impl<A: AeadInPlace<NonceSize = U12, TagSize = U16> + Send + Sync> MessageDecrypter for Record<A> {
    fn decrypt<'a>(
        &mut self,
        mut msg: InboundOpaqueMessage<'a>,
        seq: u64,
    ) -> Result<InboundPlainMessage<'a>, Error> {
        let len = msg.payload.len();
        let body_len = len.checked_sub(16).ok_or(Error::DecryptError)?;
        let (body, tag) = msg.payload.split_at_mut(body_len);
        let nonce = Nonce::new(&self.1, seq);
        self.0
            .decrypt_in_place_detached(
                (&nonce.0).into(),
                &make_tls13_aad(len),
                body,
                aes_gcm::Tag::from_slice(tag),
            )
            .map_err(|_| Error::DecryptError)?;
        msg.payload.truncate(body_len);
        msg.into_tls13_unpadded_message()
    }
}

// For AES-GCM the record carries the nonce suffix (RFC 5288 section 3).
// ChaCha20-Poly1305 derives the full nonce on both sides from the IV
// and sequence number (RFC 7905 section 2). EXPLICIT is the suffix size.
struct Tls12Algorithm<A, const EXPLICIT: usize>(PhantomData<A>);
struct Tls12Record<A, const EXPLICIT: usize>(A, Iv);

impl<A, const EXPLICIT: usize> Tls12AeadAlgorithm for Tls12Algorithm<A, EXPLICIT>
where
    A: KeyInit + AeadInPlace<NonceSize = U12, TagSize = U16> + Send + Sync + 'static,
{
    fn key_block_shape(&self) -> KeyBlockShape {
        KeyBlockShape {
            enc_key_len: A::key_size(),
            fixed_iv_len: 12 - EXPLICIT,
            explicit_nonce_len: EXPLICIT,
        }
    }

    fn encrypter(&self, key: AeadKey, iv: &[u8], extra: &[u8]) -> Box<dyn MessageEncrypter> {
        let mut base = [0; 12];
        base[..iv.len()].copy_from_slice(iv);
        base[iv.len()..].copy_from_slice(extra);
        Box::new(Tls12Record::<A, EXPLICIT>(
            A::new_from_slice(key.as_ref()).unwrap(),
            Iv::new(base),
        ))
    }

    fn decrypter(&self, key: AeadKey, iv: &[u8]) -> Box<dyn MessageDecrypter> {
        let mut base = [0; 12];
        base[..iv.len()].copy_from_slice(iv);
        Box::new(Tls12Record::<A, EXPLICIT>(
            A::new_from_slice(key.as_ref()).unwrap(),
            Iv::new(base),
        ))
    }

    fn extract_keys(
        &self,
        _: AeadKey,
        _: &[u8],
        _: &[u8],
    ) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Err(UnsupportedOperationError)
    }
}

impl<A, const EXPLICIT: usize> MessageEncrypter for Tls12Record<A, EXPLICIT>
where
    A: AeadInPlace<NonceSize = U12, TagSize = U16> + Send + Sync,
{
    fn encrypted_payload_len(&self, n: usize) -> usize {
        EXPLICIT + n + 16
    }

    fn encrypt(
        &mut self,
        msg: OutboundPlainMessage<'_>,
        seq: u64,
    ) -> Result<OutboundOpaqueMessage, Error> {
        let len = msg.payload.len();
        let mut payload = PrefixedPayload::with_capacity(self.encrypted_payload_len(len));
        let nonce = Nonce::new(&self.1, seq);
        payload.extend_from_slice(&nonce.0[12 - EXPLICIT..]);
        payload.extend_from_chunks(&msg.payload);
        let aad = make_tls12_aad(seq, msg.typ, msg.version, len);
        let tag = self
            .0
            .encrypt_in_place_detached((&nonce.0).into(), &aad, &mut payload.as_mut()[EXPLICIT..])
            .map_err(|_| Error::EncryptError)?;
        payload.extend_from_slice(&tag);
        Ok(OutboundOpaqueMessage::new(msg.typ, msg.version, payload))
    }
}

impl<A, const EXPLICIT: usize> MessageDecrypter for Tls12Record<A, EXPLICIT>
where
    A: AeadInPlace<NonceSize = U12, TagSize = U16> + Send + Sync,
{
    fn decrypt<'a>(
        &mut self,
        mut msg: InboundOpaqueMessage<'a>,
        seq: u64,
    ) -> Result<InboundPlainMessage<'a>, Error> {
        let len = msg
            .payload
            .len()
            .checked_sub(EXPLICIT + 16)
            .ok_or(Error::DecryptError)?;
        let mut nonce = Nonce::new(&self.1, seq);
        nonce.0[12 - EXPLICIT..].copy_from_slice(&msg.payload[..EXPLICIT]);
        let aad = make_tls12_aad(seq, msg.typ, msg.version, len);
        let (body, tag) = msg.payload[EXPLICIT..].split_at_mut(len);
        self.0
            .decrypt_in_place_detached((&nonce.0).into(), &aad, body, aes_gcm::Tag::from_slice(tag))
            .map_err(|_| Error::DecryptError)?;
        if len > 16_384 {
            return Err(Error::PeerSentOversizedRecord);
        }
        Ok(msg.into_plain_message_range(EXPLICIT..EXPLICIT + len))
    }
}
