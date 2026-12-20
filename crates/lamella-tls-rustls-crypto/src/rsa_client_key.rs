//! The RSA private key of a client certificate. With the `rsa-client-keys` feature the key signs the
//! client's handshake. Without it, the key is read only so that it can be compared with its
//! certificate, and the RSA signing code is not built.

use alloc::vec::Vec;
use rustls::{Error, SignatureScheme, pki_types::PrivateKeyDer};

use crate::{Random, signature::bad_key};

pub(super) use key::RsaKey;

#[cfg(feature = "rsa-client-keys")]
mod key {
    use super::*;
    use crate::signature::supported;
    use alloc::boxed::Box;
    use rand_chacha::ChaCha20Rng;
    use rsa::{
        Pss, RsaPrivateKey,
        pkcs1::DecodeRsaPrivateKey,
        pkcs1v15::Pkcs1v15Sign,
        pkcs8::{DecodePrivateKey, EncodePublicKey},
        rand_core::SeedableRng,
    };
    use rustls::crypto::SecureRandom;
    use sha2::{Digest, Sha256, Sha384, Sha512};
    use zeroize::Zeroizing;

    /// The private key, and the board's random source, which every signature needs.
    pub(crate) struct RsaKey {
        private: Box<RsaPrivateKey>,
        random: Random,
    }

    impl RsaKey {
        /// What the key can sign with. PSS is preferred. PKCS#1 can be chosen only in TLS 1.2,
        /// because TLS 1.3 requires PSS for an RSA CertificateVerify (RFC 8446 section 4.4.3).
        pub(crate) const SCHEMES: &'static [SignatureScheme] = crate::suites::RSA;

        /// Read `der` as an RSA key of 2048 to 4096 bits. The bytes returned with it are its public
        /// key as a certificate holds it (a DER SubjectPublicKeyInfo).
        pub(crate) fn load(der: &PrivateKeyDer<'_>, random: Random) -> Option<(Self, Vec<u8>)> {
            let bytes = der.secret_der();
            let key = match der {
                PrivateKeyDer::Pkcs8(_) => RsaPrivateKey::from_pkcs8_der(bytes).ok(),
                PrivateKeyDer::Pkcs1(_) => RsaPrivateKey::from_pkcs1_der(bytes).ok(),
                _ => None,
            }?;
            if !supported(&key) || key.validate().is_err() {
                return None;
            }
            let public = key.to_public_key().to_public_key_der().ok()?.into_vec();
            let private = Box::new(key);
            Some((Self { private, random }, public))
        }

        pub(crate) fn sign(&self, scheme: SignatureScheme, msg: &[u8]) -> Result<Vec<u8>, Error> {
            // Seed before entering the infallible randomness API.
            // Both encodings use RSA blinding. PSS also needs a salt.
            let mut seed = Zeroizing::new([0; 32]);
            self.random.fill(seed.as_mut())?;
            let mut rng = ChaCha20Rng::from_seed(*seed);
            let key = &self.private;
            match scheme {
                SignatureScheme::RSA_PSS_SHA256 => key.sign_with_rng(
                    &mut rng,
                    Pss::new_blinded::<Sha256>(),
                    &Sha256::digest(msg),
                ),
                SignatureScheme::RSA_PSS_SHA384 => key.sign_with_rng(
                    &mut rng,
                    Pss::new_blinded::<Sha384>(),
                    &Sha384::digest(msg),
                ),
                SignatureScheme::RSA_PSS_SHA512 => key.sign_with_rng(
                    &mut rng,
                    Pss::new_blinded::<Sha512>(),
                    &Sha512::digest(msg),
                ),
                SignatureScheme::RSA_PKCS1_SHA256 => key.sign_with_rng(
                    &mut rng,
                    Pkcs1v15Sign::new::<Sha256>(),
                    &Sha256::digest(msg),
                ),
                SignatureScheme::RSA_PKCS1_SHA384 => key.sign_with_rng(
                    &mut rng,
                    Pkcs1v15Sign::new::<Sha384>(),
                    &Sha384::digest(msg),
                ),
                SignatureScheme::RSA_PKCS1_SHA512 => key.sign_with_rng(
                    &mut rng,
                    Pkcs1v15Sign::new::<Sha512>(),
                    &Sha512::digest(msg),
                ),
                _ => return Err(bad_key()),
            }
            .map_err(|_| bad_key())
        }
    }
}

#[cfg(not(feature = "rsa-client-keys"))]
mod key {
    use super::*;
    use rsa::{
        pkcs1::{self, der::Encode},
        pkcs8::PrivateKeyInfo,
    };
    use rustls::{pki_types::alg_id, sign::public_key_to_spki};

    /// An RSA key, which this build does not sign with. It holds nothing of the key.
    pub(crate) struct RsaKey;

    impl RsaKey {
        /// Nothing: the key cannot sign in this build.
        pub(crate) const SCHEMES: &'static [SignatureScheme] = &[];

        /// Read only the public key of the RSA key in `der`, as a certificate holds it (a DER
        /// SubjectPublicKeyInfo). It tells a key that belongs to another certificate from a right one.
        pub(crate) fn load(der: &PrivateKeyDer<'_>, _: Random) -> Option<(Self, Vec<u8>)> {
            let bytes = der.secret_der();
            let key = match der {
                PrivateKeyDer::Pkcs8(_) => {
                    let info = PrivateKeyInfo::try_from(bytes).ok()?;
                    info.algorithm.assert_algorithm_oid(pkcs1::ALGORITHM_OID).ok()?;
                    info.private_key
                }
                PrivateKeyDer::Pkcs1(_) => bytes,
                _ => return None,
            };
            let key = pkcs1::RsaPrivateKey::try_from(key).ok()?;
            let public = key.public_key().to_der().ok()?;
            let public = public_key_to_spki(&alg_id::RSA_ENCRYPTION, public);
            Some((Self, public.as_ref().to_vec()))
        }

        pub(crate) fn sign(&self, _: SignatureScheme, _: &[u8]) -> Result<Vec<u8>, Error> {
            Err(bad_key())
        }
    }
}
