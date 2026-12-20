//! Certificate signature verification and client authentication.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::fmt;
use p256::{SecretKey, ecdsa};
use rsa::{
    RsaPublicKey,
    pkcs1::DecodeRsaPublicKey,
    pkcs1v15,
    pkcs8::{DecodePrivateKey, EncodePublicKey},
    pss,
    signature::{Signer as _, Verifier, hazmat::PrehashVerifier},
    traits::PublicKeyParts,
};
use rustls::{
    Error, SignatureAlgorithm, SignatureScheme,
    crypto::{KeyProvider, WebPkiSupportedAlgorithms},
    pki_types::{
        AlgorithmIdentifier, InvalidSignature, PrivateKeyDer, SignatureVerificationAlgorithm,
        SubjectPublicKeyInfoDer, alg_id,
    },
    sign::{Signer, SigningKey},
};
use sha2::{Digest, Sha256, Sha384, Sha512};
use zeroize::Zeroizing;

use crate::{Device, rsa_client_key::RsaKey};

#[derive(Debug)]
enum Verify {
    P256Sha256,
    P256Sha384,
    P384Sha384,
    Ed25519,
    Pkcs256,
    Pkcs384,
    Pkcs512,
    Pss256,
    Pss384,
    Pss512,
}

use Verify::*;

pub(super) const ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[
        &P256Sha256,
        &P384Sha384,
        &P256Sha384,
        &Ed25519,
        &Pkcs256,
        &Pkcs384,
        &Pkcs512,
        &Pss256,
        &Pss384,
        &Pss512,
    ],
    mapping: &[
        (SignatureScheme::ECDSA_NISTP256_SHA256, &[&P256Sha256]),
        // In TLS 1.3 this scheme names a P-384 key (RFC 8446 section 4.2.3),
        // so the first candidate is the TLS 1.3 one. TLS 1.2 also allows a
        // P-256 key that signs with SHA-384.
        (
            SignatureScheme::ECDSA_NISTP384_SHA384,
            &[&P384Sha384, &P256Sha384],
        ),
        (SignatureScheme::ED25519, &[&Ed25519]),
        (SignatureScheme::RSA_PSS_SHA256, &[&Pss256]),
        (SignatureScheme::RSA_PSS_SHA384, &[&Pss384]),
        (SignatureScheme::RSA_PSS_SHA512, &[&Pss512]),
        (SignatureScheme::RSA_PKCS1_SHA256, &[&Pkcs256]),
        (SignatureScheme::RSA_PKCS1_SHA384, &[&Pkcs384]),
        (SignatureScheme::RSA_PKCS1_SHA512, &[&Pkcs512]),
    ],
};

pub(super) fn supported(key: &impl PublicKeyParts) -> bool {
    (2048..=4096).contains(&key.n().bits())
}

impl SignatureVerificationAlgorithm for Verify {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        match self {
            P256Sha256 | P256Sha384 => alg_id::ECDSA_P256,
            P384Sha384 => alg_id::ECDSA_P384,
            Ed25519 => alg_id::ED25519,
            _ => alg_id::RSA_ENCRYPTION,
        }
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        match self {
            P256Sha256 => alg_id::ECDSA_SHA256,
            P256Sha384 | P384Sha384 => alg_id::ECDSA_SHA384,
            Ed25519 => alg_id::ED25519,
            Pkcs256 => alg_id::RSA_PKCS1_SHA256,
            Pkcs384 => alg_id::RSA_PKCS1_SHA384,
            Pkcs512 => alg_id::RSA_PKCS1_SHA512,
            Pss256 => alg_id::RSA_PSS_SHA256,
            Pss384 => alg_id::RSA_PSS_SHA384,
            Pss512 => alg_id::RSA_PSS_SHA512,
        }
    }

    fn verify_signature(&self, der: &[u8], msg: &[u8], sig: &[u8]) -> Result<(), InvalidSignature> {
        if matches!(self, P256Sha256 | P256Sha384) {
            if der.len() != 65 || der[0] != 4 {
                return Err(InvalidSignature);
            }
            let key = ecdsa::VerifyingKey::from_sec1_bytes(der).map_err(|_| InvalidSignature)?;
            let sig = ecdsa::Signature::from_der(sig).map_err(|_| InvalidSignature)?;
            if matches!(self, P256Sha384) {
                return key
                    .verify_prehash(&Sha384::digest(msg), &sig)
                    .map_err(|_| InvalidSignature);
            }
            return key.verify(msg, &sig).map_err(|_| InvalidSignature);
        }
        if matches!(self, P384Sha384) {
            if der.len() != 97 || der[0] != 4 {
                return Err(InvalidSignature);
            }
            let key =
                p384::ecdsa::VerifyingKey::from_sec1_bytes(der).map_err(|_| InvalidSignature)?;
            let sig = p384::ecdsa::Signature::from_der(sig).map_err(|_| InvalidSignature)?;
            return key.verify(msg, &sig).map_err(|_| InvalidSignature);
        }
        if matches!(self, Ed25519) {
            let bytes = der.try_into().map_err(|_| InvalidSignature)?;
            let key =
                ed25519_dalek::VerifyingKey::from_bytes(bytes).map_err(|_| InvalidSignature)?;
            let sig = ed25519_dalek::Signature::from_slice(sig).map_err(|_| InvalidSignature)?;
            return key.verify_strict(msg, &sig).map_err(|_| InvalidSignature);
        }
        if der.len() > 544 {
            return Err(InvalidSignature);
        }
        let key = RsaPublicKey::from_pkcs1_der(der).map_err(|_| InvalidSignature)?;
        if !supported(&key) || sig.len() != key.size() {
            return Err(InvalidSignature);
        }
        macro_rules! verify {
            ($kind:ident, $hash:ty) => {{
                let sig = $kind::Signature::try_from(sig).map_err(|_| InvalidSignature)?;
                $kind::VerifyingKey::<$hash>::new(key).verify(msg, &sig)
            }};
        }
        match self {
            P256Sha256 | P256Sha384 | P384Sha384 | Ed25519 => return Err(InvalidSignature),
            Pkcs256 => verify!(pkcs1v15, Sha256),
            Pkcs384 => verify!(pkcs1v15, Sha384),
            Pkcs512 => verify!(pkcs1v15, Sha512),
            Pss256 => verify!(pss, Sha256),
            Pss384 => verify!(pss, Sha384),
            Pss512 => verify!(pss, Sha512),
        }
        .map_err(|_| InvalidSignature)
    }
}

enum Key {
    Ec(ecdsa::SigningKey),
    Rsa(RsaKey),
}

struct Identity {
    key: Arc<Key>,
    spki: Vec<u8>,
}

pub(super) fn bad_key() -> Error {
    Error::General("Invalid or unsupported client key".into())
}

impl KeyProvider for Device {
    fn load_private_key(&self, der: PrivateKeyDer<'static>) -> Result<Arc<dyn SigningKey>, Error> {
        let der = Zeroizing::new(der);
        let bytes = der.secret_der();
        let ec = match &*der {
            PrivateKeyDer::Pkcs8(_) => SecretKey::from_pkcs8_der(bytes).ok(),
            PrivateKeyDer::Sec1(_) => SecretKey::from_sec1_der(bytes).ok(),
            _ => None,
        };
        let (key, spki) = if let Some(key) = ec {
            let public = key.public_key().to_public_key_der();
            let spki = public.map_err(|_| bad_key())?.into_vec();
            (Key::Ec(key.into()), spki)
        } else {
            let (key, spki) = RsaKey::load(&der, self.random).ok_or_else(bad_key)?;
            (Key::Rsa(key), spki)
        };
        Ok(Arc::new(Identity {
            key: Arc::new(key),
            spki,
        }))
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.algorithm().fmt(f)
    }
}

impl SigningKey for Identity {
    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(self.spki.as_slice().into())
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        match *self.key {
            Key::Ec(_) => SignatureAlgorithm::ECDSA,
            Key::Rsa(_) => SignatureAlgorithm::RSA,
        }
    }

    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let schemes: &[SignatureScheme] = match *self.key {
            Key::Ec(_) => &[SignatureScheme::ECDSA_NISTP256_SHA256],
            Key::Rsa(_) => RsaKey::SCHEMES,
        };
        let scheme = schemes.iter().find(|s| offered.contains(s))?;
        Some(Box::new(Sign(self.key.clone(), *scheme)))
    }
}

struct Sign(Arc<Key>, SignatureScheme);

impl fmt::Debug for Sign {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.1.fmt(f)
    }
}

impl Signer for Sign {
    fn scheme(&self) -> SignatureScheme {
        self.1
    }

    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, Error> {
        match &*self.0 {
            Key::Ec(key) => {
                let sig: ecdsa::Signature = key.try_sign(msg).map_err(|_| bad_key())?;
                Ok(sig.to_der().as_bytes().to_vec())
            }
            Key::Rsa(key) => key.sign(self.1, msg),
        }
    }
}
