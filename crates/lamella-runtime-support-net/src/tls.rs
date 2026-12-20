//! TLS for a compiled program: the functions that the class library's `SslStream` calls (`TlsNative`, in
//! `corlib/System/Net/Security/TlsNative.cs`), over the `TlsBackend` trait that the interpreter binds too. Each function
//! answers what the interpreter's answers, number for number.
//!
//! An archive has one engine, which its features name: Mbed TLS (`tls`) or rustls (`tls-rustls`). Until one is installed
//! every call answers that it failed, and `SslStream` throws `AuthenticationException`.

use alloc::boxed::Box;

use lamella_cil_runtime::tls::{
    ClientIdentity, IdentityError, PlainRead, TlsBackend, TlsStack, TlsVersionRange, VerifyMode,
};

#[cfg(feature = "tls-rustls")]
use crate::engine_stack::EngineStack;
#[cfg(feature = "tls-rustls")]
use crate::records::Records;
use crate::{in_slice, managed_text, out_slice, tls_cells};

#[cfg(all(feature = "tls", feature = "tls-rustls"))]
compile_error!("an archive has one TLS engine: select `tls`, which is Mbed TLS, or `tls-rustls`, not both");

/// What TLS keeps in the network's region. It lies beside the network's own cells and not among them, because an engine at
/// work reads the network's clock while its own cell is borrowed.
pub(crate) struct TlsCells {
    engine: Option<Box<dyn TlsBackend>>,
    /// The stack that the engine's calls run on, or none for the stack of whoever calls.
    #[cfg(feature = "tls-rustls")]
    pub(crate) stack: Option<EngineStack>,
    /// The memory of the sessions' records, or none for the network's region.
    #[cfg(feature = "tls-rustls")]
    pub(crate) records: Option<Records>,
    /// The memory of a test harness's server, and whether the server is at work, so that every allocation is its own.
    #[cfg(feature = "tls-test-server")]
    pub(crate) server: Option<Records>,
    #[cfg(feature = "tls-test-server")]
    pub(crate) serving: bool,
}

impl TlsCells {
    pub(crate) const fn empty() -> Self {
        TlsCells {
            engine: None,
            #[cfg(feature = "tls-rustls")]
            stack: None,
            #[cfg(feature = "tls-rustls")]
            records: None,
            #[cfg(feature = "tls-test-server")]
            server: None,
            #[cfg(feature = "tls-test-server")]
            serving: false,
        }
    }
}

/// Installs the TLS engine. The image does this before its program runs, after [`crate::lamella_net_rt_init_ram`]; an engine
/// that was installed before goes, with its sessions.
pub fn install_tls(engine: Box<dyn TlsBackend>) {
    if let Some(cells) = tls_cells() {
        unsafe { (*cells).engine = Some(engine) };
    }
}

/// Takes the TLS engine out again, with every session that is still open, once the program has ended. Every call that comes
/// after it answers that it failed.
pub fn remove_tls() {
    if let Some(cells) = tls_cells() {
        unsafe { (*cells).engine = None };
    }
}

/// Installs the vendored mbedTLS engine (the device default).
#[cfg(feature = "tls")]
pub fn install_mbedtls() {
    install_tls(Box::new(lamella_tls_mbedtls::MbedTlsDevice::new()));
}

/// Runs `operation` on the installed engine, on the engine's own stack where it has one, or answers `error` when there is no
/// engine, and when a call comes in the middle of another one.
fn with_tls<T>(error: T, operation: impl FnOnce(&mut dyn TlsBackend) -> T) -> T {
    let Some(cells) = tls_cells() else { return error };
    let Some(engine) = (unsafe { (*core::ptr::addr_of_mut!((*cells).engine)).as_deref_mut() }) else { return error };
    #[cfg(feature = "tls-rustls")]
    if let Some(stack) = unsafe { (*core::ptr::addr_of!((*cells).stack)).as_ref() } {
        return stack.run(|| operation(engine)).unwrap_or(error);
    }
    operation(engine)
}

/// [`with_tls`], for a call that begins to use TLS: a configuration, or the check of a certificate with its key. It is where an
/// image says that its program can speak TLS. The reference below keeps `lamella_run_with_tls` in the link, and the image then
/// has the engine and the memory for it. The image of a program that makes none of these calls has neither.
fn with_opened_tls<T>(error: T, operation: impl FnOnce(&mut dyn TlsBackend) -> T) -> T {
    #[cfg(all(feature = "own-network", feature = "tls-rustls"))]
    core::hint::black_box(
        crate::lamella_run_with_tls as unsafe extern "C" fn(extern "C" fn() -> i32, *mut u8, usize) -> i32,
    );
    with_tls(error, operation)
}

/// `TlsNative.DefaultStack()`: the engine that is compiled in, 1 for Mbed TLS and 2 for the device's rustls.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_default_stack() -> i32 {
    with_tls(1, |tls| tls.default_stack())
}

/// `TlsNative.ClientConfig(stack, verifyMode, protocols, rootsPem)`: a client's configuration, or -1. The roots do not cross:
/// the engine trusts its own.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_client_config(stack: i32, verify: i32, protocols: i32) -> i32 {
    configure(stack, verify, protocols, None)
}

/// `TlsNative.ClientConfigIdentity(stack, verifyMode, protocols, rootsPem, chain, key)`: a configuration whose client presents
/// `chain`, with the key of its first certificate, when the server asks for one. A negative answer says why not
/// ([`refusal`]).
///
/// # Safety
/// `chain` and `key` must reference `chain_len` and `key_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_client_config_identity(
    stack: i32,
    verify: i32,
    protocols: i32,
    chain: *const u8,
    chain_len: u32,
    key: *const u8,
    key_len: u32,
) -> i32 {
    let identity = unsafe { ClientIdentity { chain: in_slice(chain, chain_len), key: in_slice(key, key_len) } };
    configure(stack, verify, protocols, Some(identity))
}

fn configure(stack: i32, verify: i32, protocols: i32, identity: Option<ClientIdentity<'_>>) -> i32 {
    let Some(versions) = TlsVersionRange::from_ssl_protocols(protocols) else {
        return -1;
    };
    with_opened_tls(-1, |tls| {
        match tls.client_config_with_versions(
            TlsStack::from_i32(stack),
            VerifyMode::from_i32(verify),
            None,
            identity,
            versions,
        ) {
            Ok(config) => config as i32,
            Err(error) => refusal(error),
        }
    })
}

/// `TlsNative.CheckIdentity(chain, key)`: whether the engine could present `chain` with `key`. 1 is yes, 0 is "not checked",
/// and a negative answer is a [`refusal`] of the pair.
///
/// # Safety
/// `chain` and `key` must reference `chain_len` and `key_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_check_identity(
    chain: *const u8,
    chain_len: u32,
    key: *const u8,
    key_len: u32,
) -> i32 {
    let identity = unsafe { ClientIdentity { chain: in_slice(chain, chain_len), key: in_slice(key, key_len) } };
    with_opened_tls(0, |tls| match tls.check_identity(identity) {
        Ok(()) => 1,
        Err(IdentityError::Unsupported | IdentityError::Configuration) => 0,
        Err(error) => refusal(error),
    })
}

/// What the class library reads for a client's certificate that the engine does not take: -2 it presents none at all, -3 the
/// chain cannot be read, -4 the key cannot be read, -5 the key is not the certificate's, -6 it does not sign with an RSA key.
/// -1 is a configuration that failed for another reason.
fn refusal(error: IdentityError) -> i32 {
    match error {
        IdentityError::Configuration => -1,
        IdentityError::Unsupported => -2,
        IdentityError::Certificate => -3,
        IdentityError::Key => -4,
        IdentityError::Mismatch => -5,
        IdentityError::RsaKeyRefused => -6,
    }
}

/// `TlsNative.ClientNew(config, targetHost)`: a session handle, or a negative failure.
/// `host` is the managed string's UTF-16 units.
///
/// # Safety
/// `host` must reference `host_len` readable units.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_client_new(config: i32, host: *const u16, host_len: u32) -> i32 {
    let name = unsafe { managed_text(host, host_len) };
    with_tls(-1, |tls| match tls.client_new(config as u32, &name) {
        Some(session) => session as i32,
        None => -1,
    })
}

/// `TlsNative.ServerConfig(stack, identity, password)`: a server's configuration, -1 when it fails, or -2 from an engine that
/// is a client only.
///
/// # Safety
/// `identity` must reference `identity_len` readable bytes, and `password` `password_len` readable units.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_server_config(
    stack: i32,
    identity: *const u8,
    identity_len: u32,
    password: *const u16,
    password_len: u32,
) -> i32 {
    let (identity, password) = unsafe { (in_slice(identity, identity_len), managed_text(password, password_len)) };
    with_opened_tls(-2, |tls| {
        if tls.client_only() {
            return -2;
        }
        tls.server_config(TlsStack::from_i32(stack), identity, &password).map_or(-1, |config| config as i32)
    })
}

/// `TlsNative.ServerNew(config)`: a session handle, or a negative failure.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_server_new(config: i32) -> i32 {
    with_tls(-1, |tls| tls.server_new(config as u32).map_or(-1, |session| session as i32))
}

/// `TlsNative.Process(tls)`: the session state (0 handshaking / 1 established /
/// 2 closed / 3 error).
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_process(tls: i32) -> i32 {
    with_tls(3, |engine| engine.process(tls as u32).as_i32())
}

/// `TlsNative.WantsWrite(tls)`: 1 when outgoing ciphertext is queued.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_wants_write(tls: i32) -> i32 {
    with_tls(0, |engine| i32::from(engine.wants_write(tls as u32)))
}

/// `TlsNative.WriteTls(tls, buffer, offset, count)` pre-offset: ciphertext drained
/// into the buffer.
///
/// # Safety
/// `out` must reference `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_write_tls(tls: i32, out: *mut u8, len: u32) -> i32 {
    let buffer = unsafe { out_slice(out, len) };
    with_tls(0, |engine| engine.write_tls(tls as u32, buffer) as i32)
}

/// `TlsNative.ReadTls(tls, buffer, offset, count)` pre-offset: ciphertext consumed
/// from the buffer.
///
/// # Safety
/// `input` must reference `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_read_tls(tls: i32, input: *const u8, len: u32) -> i32 {
    let buffer = unsafe { in_slice(input, len) };
    with_tls(0, |engine| engine.read_tls(tls as u32, buffer) as i32)
}

/// `TlsNative.ReadPlain(tls, buffer, offset, count)` pre-offset: plaintext read, 0 =
/// none available yet, -2 = the peer closed (the managed `PlainClosed`), -1 = the session
/// failed (the managed `PlainFailed`).
///
/// # Safety
/// `out` must reference `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_read_plain(tls: i32, out: *mut u8, len: u32) -> i32 {
    let buffer = unsafe { out_slice(out, len) };
    with_tls(-2, |engine| match engine.read_plain(tls as u32, buffer) {
        PlainRead::Data(read) => read as i32,
        PlainRead::Closed => -2,
        PlainRead::Failed => -1,
    })
}

/// `TlsNative.WritePlain(tls, buffer, offset, count)` pre-offset: plaintext accepted
/// for encryption, or -1 when the session has failed.
///
/// # Safety
/// `input` must reference `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_write_plain(tls: i32, input: *const u8, len: u32) -> i32 {
    let buffer = unsafe { in_slice(input, len) };
    with_tls(0, |engine| engine.write_plain(tls as u32, buffer).map_or(-1, |accepted| accepted as i32))
}

/// `TlsNative.PeerCert(tls, buffer)`: the peer certificate's full DER length (written
/// when it fits), 0 when none.
///
/// # Safety
/// `out` must reference `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lamella_tls_peer_cert(tls: i32, out: *mut u8, len: u32) -> i32 {
    let buffer = unsafe { out_slice(out, len) };
    with_tls(0, |engine| engine.peer_cert(tls as u32, buffer) as i32)
}

/// `TlsNative.PeerAlert(tls)`: the number of the alert with which the peer ended the session, or -1 when it sent none.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_peer_alert(tls: i32) -> i32 {
    with_tls(-1, |engine| engine.peer_alert(tls as u32).map_or(-1, i32::from))
}

/// `TlsNative.SessionFlags(tls)`: what the engine found when it checked the peer's certificate
/// (`lamella_cil_runtime::tls::session_flag`). 0 is "no report", which the class library takes for a chain that nobody
/// checked; a certificate that was checked and is good has a report that says so.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_session_flags(tls: i32) -> i32 {
    with_tls(0, |engine| engine.session_flags(tls as u32))
}

/// `TlsNative.CloseNotify(tls)`: queues the close alert for the peer. The class library sends it before it closes the session.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_close_notify(tls: i32) {
    with_tls((), |engine| engine.close_notify(tls as u32));
}

/// `TlsNative.CloseTls(tls)`.
#[unsafe(no_mangle)]
pub extern "C" fn lamella_tls_close(tls: i32) {
    with_tls((), |engine| engine.close(tls as u32));
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;
    use std::sync::{Arc, Mutex};
    use std::vec::Vec;

    use lamella_cil_runtime::tls::{TlsConfigHandle, TlsHandle, TlsState, session_flag};

    use super::*;

    /// An engine that writes down what it is asked and answers what each test looks for.
    #[derive(Debug)]
    struct Told(Arc<Mutex<Vec<String>>>);

    impl Told {
        fn note(&self, what: std::fmt::Arguments<'_>) {
            self.0.lock().unwrap().push(std::format!("{what}"));
        }
    }

    impl TlsBackend for Told {
        fn default_stack(&self) -> i32 {
            2
        }
        fn client_config(&mut self, _: TlsStack, _: VerifyMode, _: Option<&[u8]>) -> Option<TlsConfigHandle> {
            unreachable!("the entry points name the versions")
        }
        fn client_config_with_versions(
            &mut self,
            stack: TlsStack,
            verify: VerifyMode,
            roots: Option<&[u8]>,
            identity: Option<ClientIdentity<'_>>,
            versions: TlsVersionRange,
        ) -> Result<TlsConfigHandle, IdentityError> {
            assert!(roots.is_none(), "a compiled program passes no roots");
            self.note(format_args!("config {stack:?} {verify:?} {:?}..{:?}", versions.min, versions.max));
            match identity {
                None => Ok(3),
                Some(ClientIdentity { chain: b"chain", key: b"key" }) => Ok(4),
                Some(ClientIdentity { chain: b"chain", .. }) => Err(IdentityError::Mismatch),
                Some(_) => Err(IdentityError::Certificate),
            }
        }
        fn check_identity(&mut self, identity: ClientIdentity<'_>) -> Result<(), IdentityError> {
            match identity.key {
                b"key" => Ok(()),
                b"rsa" => Err(IdentityError::RsaKeyRefused),
                b"none" => Err(IdentityError::Unsupported),
                _ => Err(IdentityError::Key),
            }
        }
        fn server_config(&mut self, _: TlsStack, _: &[u8], _: &str) -> Option<TlsConfigHandle> {
            None
        }
        fn client_new(&mut self, config: TlsConfigHandle, hostname: &str) -> Option<TlsHandle> {
            self.note(format_args!("session {config} to {hostname}"));
            Some(9)
        }
        fn server_new(&mut self, _: TlsConfigHandle) -> Option<TlsHandle> {
            None
        }
        fn process(&mut self, _: TlsHandle) -> TlsState {
            TlsState::Handshaking
        }
        fn wants_write(&mut self, _: TlsHandle) -> bool {
            false
        }
        fn write_tls(&mut self, _: TlsHandle, _: &mut [u8]) -> usize {
            0
        }
        fn read_tls(&mut self, _: TlsHandle, _: &[u8]) -> usize {
            0
        }
        fn read_plain(&mut self, _: TlsHandle, _: &mut [u8]) -> PlainRead {
            PlainRead::Data(0)
        }
        fn write_plain(&mut self, _: TlsHandle, _: &[u8]) -> Option<usize> {
            None
        }
        fn peer_cert(&mut self, _: TlsHandle, _: &mut [u8]) -> usize {
            0
        }
        fn session_flags(&mut self, tls: TlsHandle) -> i32 {
            if tls == 9 { session_flag::REPORT_PRESENT | session_flag::CHAIN_ERRORS } else { 0 }
        }
        fn peer_alert(&mut self, tls: TlsHandle) -> Option<u8> {
            (tls == 9).then_some(48)
        }
        fn close_notify(&mut self, tls: TlsHandle) {
            self.note(format_args!("goodbye {tls}"));
        }
        fn close(&mut self, tls: TlsHandle) {
            self.note(format_args!("close {tls}"));
        }
    }

    /// Gives the crate a region of its own with [`Told`] in it, and runs `test` with the list of what it was asked.
    fn with_told(test: impl FnOnce(&Mutex<Vec<String>>)) {
        let _turn = crate::tests::REGION_IN_USE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let region = std::vec![0u128; 1024].leak();
        unsafe { crate::lamella_net_rt_init_ram(region.as_mut_ptr().cast(), 16 * 1024) };
        let told = Arc::new(Mutex::new(Vec::new()));
        install_tls(Box::new(Told(told.clone())));
        test(&told);
        remove_tls();
    }

    /// A managed string crosses as the address of its UTF-16 units and their number.
    #[test]
    fn a_session_is_opened_to_the_host_that_the_program_names() {
        with_told(|told| {
            let host: Vec<u16> = "example.com".encode_utf16().collect();
            let config = lamella_tls_client_config(2, 3, 12288);
            let session = unsafe { lamella_tls_client_new(config, host.as_ptr(), host.len() as u32) };
            assert_eq!((config, session), (3, 9));
            assert_eq!(*told.lock().unwrap(), ["config Rustls Report Tls13..Tls13", "session 3 to example.com"]);
        });
    }

    /// Each answer is the number that the interpreter gives for it, which `SslStream` reads.
    #[test]
    fn the_report_the_alert_and_the_close_cross_as_the_interpreter_has_them() {
        with_told(|told| {
            assert_eq!(lamella_tls_session_flags(9), 0b1010, "a report, with an error in the chain");
            assert_eq!(lamella_tls_session_flags(1), 0, "no report");
            assert_eq!((lamella_tls_peer_alert(9), lamella_tls_peer_alert(1)), (48, -1));
            lamella_tls_close_notify(9);
            lamella_tls_close(9);
            assert_eq!(*told.lock().unwrap(), ["goodbye 9", "close 9"]);
            assert_eq!(lamella_tls_client_config(2, 0, 48), -1, "SSL 3.0 alone: no version that an engine has");
        });
    }

    #[test]
    fn a_client_certificate_is_taken_or_refused_by_name() {
        with_told(|_| {
            let config = |chain: &[u8], key: &[u8]| unsafe {
                lamella_tls_client_config_identity(
                    2, 0, 0, chain.as_ptr(), chain.len() as u32, key.as_ptr(), key.len() as u32,
                )
            };
            assert_eq!(config(b"chain", b"key"), 4);
            assert_eq!(config(b"chain", b"another"), -5);
            assert_eq!(config(b"", b"key"), -3);
            let check = |key: &[u8]| unsafe {
                lamella_tls_check_identity(b"chain".as_ptr(), 5, key.as_ptr(), key.len() as u32)
            };
            assert_eq!((check(b"key"), check(b"bad"), check(b"rsa"), check(b"none")), (1, -4, -6, 0));
        });
    }

    #[test]
    fn without_an_engine_every_call_answers_that_it_failed() {
        with_told(|told| {
            remove_tls();
            let host = [b'h' as u16];
            assert_eq!(lamella_tls_default_stack(), 1);
            assert_eq!(lamella_tls_client_config(2, 0, 0), -1);
            assert_eq!(unsafe { lamella_tls_client_new(0, host.as_ptr(), 1) }, -1);
            assert_eq!(lamella_tls_process(0), 3);
            assert_eq!((lamella_tls_session_flags(0), lamella_tls_peer_alert(0)), (0, -1));
            assert!(told.lock().unwrap().is_empty());
        });
    }
}
