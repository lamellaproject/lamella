//! A socket-free TLS client for the interpreter.
//!
//! The caller drains ciphertext after processing each batch. Supply an
//! empty ciphertext slice only when the transport reaches EOF. A partial
//! record or unfinished handshake at EOF fails the session.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod adapter;
mod client;
mod export;
mod memory;
mod queues;
mod trust;

pub use adapter::RustlsDevice;
pub use lamella_tls_rustls_crypto::{
    Device, EXCHANGE_STACK_BYTES, ExchangeStack, LendStack, RSA_CLIENT_KEYS,
};
pub use memory::{AllocateBuffer, Area, SelectArea};
pub use queues::RecordQueues;
pub use rustls::{HandshakeKind, NamedGroup};
pub use trust::RootLookup;

#[cfg(test)]
mod tests;
