//! Ephemeral client key shares. The hybrid share is the ML-KEM-768 public
//! key followed by the X25519 public key. The server's reply is the ML-KEM
//! ciphertext followed by its X25519 share, and the shared secret is the
//! ML-KEM secret followed by the X25519 secret.

use alloc::{boxed::Box, vec, vec::Vec};
use p256::{PublicKey, SecretKey, ecdh::diffie_hellman, elliptic_curve::sec1::ToEncodedPoint};
use rustls::{
    Error, NamedGroup, PeerMisbehaved, ProtocolVersion,
    crypto::{ActiveKeyExchange, GetRandomFailed, SecureRandom, SharedSecret, SupportedKxGroup},
    ffdhe_groups::FfdheGroup,
};
use x25519_dalek::{PublicKey as XPublic, StaticSecret};
use zeroize::Zeroizing;

use crate::{ExchangeStack, Random, kem};

#[derive(Debug)]
pub(super) struct Group(
    pub(super) NamedGroup,
    pub(super) Random,
    pub(super) ExchangeStack,
);

impl SupportedKxGroup for Group {
    fn name(&self) -> NamedGroup {
        self.0
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
            || (version == ProtocolVersion::TLSv1_2
                && matches!(self.0, NamedGroup::X25519 | NamedGroup::secp256r1))
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let mut bytes = Zeroizing::new([0; 32]);
        if self.0 == NamedGroup::secp256r1 {
            // Reject scalars outside the field. Bound retries if the
            // entropy source malfunctions without declaring failure.
            for _ in 0..8 {
                self.1.fill(bytes.as_mut())?;
                if let Ok(secret) = SecretKey::from_slice(bytes.as_ref()) {
                    let share = secret.public_key().to_encoded_point(false);
                    return Ok(Box::new(P256 { secret, share }));
                }
            }
            return Err(GetRandomFailed.into());
        }

        self.1.fill(bytes.as_mut())?;
        let secret = StaticSecret::from(*bytes);
        let public = XPublic::from(&secret);
        let (share, kem) = if self.0 == NamedGroup::X25519MLKEM768 {
            let mut share = vec![0; kem::PUBLIC + 32];
            let kem = kem::Key::generate(self.1, self.2, &mut share[..kem::PUBLIC])?;
            share[kem::PUBLIC..].copy_from_slice(public.as_bytes());
            (share, Some(kem))
        } else {
            (public.as_bytes().to_vec(), None)
        };
        Ok(Box::new(X25519 { secret, share, kem }))
    }
}

fn invalid() -> Error {
    Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
}

struct X25519 {
    secret: StaticSecret,
    share: Vec<u8>,
    kem: Option<kem::Key>,
}

impl X25519 {
    fn exchange(&self, peer: &[u8]) -> Result<x25519_dalek::SharedSecret, Error> {
        let bytes: [u8; 32] = peer.try_into().map_err(|_| invalid())?;
        let dh = self.secret.diffie_hellman(&XPublic::from(bytes));
        if !dh.was_contributory() {
            return Err(invalid());
        }
        Ok(dh)
    }
}

impl ActiveKeyExchange for X25519 {
    fn group(&self) -> NamedGroup {
        if self.kem.is_some() {
            NamedGroup::X25519MLKEM768
        } else {
            NamedGroup::X25519
        }
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        self.kem
            .as_ref()
            .map(|_| (NamedGroup::X25519, &self.share[kem::PUBLIC..]))
    }

    fn complete_hybrid_component(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        Ok(SharedSecret::from(&self.exchange(peer)?.as_bytes()[..]))
    }

    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let Some(kem) = &self.kem else {
            return self.complete_hybrid_component(peer);
        };
        let (ct, x) = peer.split_at_checked(kem::CIPHERTEXT).ok_or_else(invalid)?;
        let dh = self.exchange(x)?;
        let mut both = Zeroizing::new(vec![0; 64]);
        kem.decapsulate(ct, &mut both[..32])?;
        both[32..].copy_from_slice(dh.as_bytes());
        Ok(SharedSecret::from(core::mem::take(&mut *both)))
    }
}

struct P256 {
    secret: SecretKey,
    share: p256::EncodedPoint,
}

impl ActiveKeyExchange for P256 {
    fn group(&self) -> NamedGroup {
        NamedGroup::secp256r1
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn pub_key(&self) -> &[u8] {
        self.share.as_bytes()
    }

    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        if peer.len() != 65 || peer[0] != 4 {
            return Err(invalid());
        }
        let public = PublicKey::from_sec1_bytes(peer).map_err(|_| invalid())?;
        let dh = diffie_hellman(self.secret.to_nonzero_scalar(), public.as_affine());
        Ok(SharedSecret::from(&dh.raw_secret_bytes()[..]))
    }
}
