//! Crypto for a TLS client using the board's entropy and wall clock.

#![no_std]

extern crate alloc;

use alloc::vec;
use core::time::Duration;
use rustls::{
    NamedGroup,
    crypto::{CryptoProvider, GetRandomFailed, SecureRandom},
    pki_types::UnixTime,
    time_provider::TimeProvider,
};
use zeroize::Zeroize;

mod kem;
mod kx;
mod rsa_client_key;
mod signature;
mod suites;

pub use kem::{EXCHANGE_STACK_BYTES, ExchangeStack, LendStack};

#[cfg(test)]
mod tests;

/// Whether this build signs with the RSA key of a client certificate, the `rsa-client-keys` feature.
/// Without it, an RSA key still loads, so that it can be compared with its certificate, but it
/// offers no signature scheme.
pub const RSA_CLIENT_KEYS: bool = cfg!(feature = "rsa-client-keys");

/// Bind the random source to every group and signer in a provider. The
/// source must fill the entire request from a cryptographic generator or
/// return false. It must be safe to call concurrently.
#[derive(Debug)]
pub struct Device {
    random: Random,
    groups: [kx::Group; 3],
}

#[derive(Clone, Copy, Debug)]
struct Random(fn(&mut [u8]) -> bool);

impl Device {
    /// Use the same entropy hook as the board's other TLS clients, and run
    /// the post-quantum key exchange on `stack`.
    pub const fn new(source: fn(&mut [u8]) -> bool, stack: ExchangeStack) -> Self {
        let random = Random(source);
        Self {
            random,
            groups: [
                kx::Group(NamedGroup::X25519MLKEM768, random, stack),
                kx::Group(NamedGroup::X25519, random, stack),
                kx::Group(NamedGroup::secp256r1, random, stack),
            ],
        }
    }

    /// Offer the hybrid first on x86-64 and bare-metal Arm, where ML-KEM
    /// has a stack to run on. Other targets offer X25519 and P-256. In TLS 1.3
    /// the server can select the offered X25519 share directly or request
    /// P-256 in a HelloRetryRequest during the same handshake. See
    /// RFC 8446 sections 4.2.7 and 4.2.8.
    pub fn provider(&'static self) -> CryptoProvider {
        CryptoProvider {
            cipher_suites: suites::SUITES.to_vec(),
            kx_groups: if cfg!(any(
                target_arch = "x86_64",
                all(target_arch = "arm", target_os = "none")
            )) {
                vec![&self.groups[0], &self.groups[1], &self.groups[2]]
            } else {
                vec![&self.groups[1], &self.groups[2]]
            },
            signature_verification_algorithms: signature::ALGORITHMS,
            secure_random: self,
            key_provider: self,
        }
    }
}

impl SecureRandom for Device {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), GetRandomFailed> {
        self.random.fill(bytes)
    }
}

impl SecureRandom for Random {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), GetRandomFailed> {
        if !(self.0)(bytes) {
            bytes.zeroize();
            return Err(GetRandomFailed);
        }
        Ok(())
    }
}

/// A board wall clock. An unset clock cannot validate certificate dates.
#[derive(Clone, Copy, Debug)]
pub struct Clock(fn() -> u64);

impl Clock {
    /// Read Unix seconds, with zero indicating an unset clock.
    pub const fn new(source: fn() -> u64) -> Self {
        Self(source)
    }
}

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        let now = (self.0)();
        (now != 0).then(|| UnixTime::since_unix_epoch(Duration::from_secs(now)))
    }
}
