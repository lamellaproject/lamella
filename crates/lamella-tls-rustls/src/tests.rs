use super::*;
use lamella_cil_runtime::tls::{
    ClientIdentity, IdentityError, TlsBackend, TlsStack, TlsVersion, TlsVersionRange, VerifyMode,
};
#[cfg(target_arch = "x86_64")]
use lamella_cil_runtime::tls::{PlainRead, TlsState};

static DEVICE: Device = Device::new(
    |bytes| {
        bytes.fill(23);
        true
    },
    ExchangeStack::Caller,
);

fn engine() -> RustlsDevice {
    RustlsDevice::new(&DEVICE, || 1_780_000_000)
}

#[test]
fn invalid_certificates_and_unavailable_buffers_cannot_escape_to_another_heap() {
    let mut e = RustlsDevice::with_allocator(
        &DEVICE,
        || 1_780_000_000,
        |_| Area::Default,
        |_| panic!("invalid certificate reached the buffer allocator"),
    );
    let pin = VerifyMode::PinnedCert;
    assert!(
        e.client_config(TlsStack::Rustls, pin, Some(&[0x30, 0]))
            .is_none()
    );
    let root = lamella_tls_roots::root_der(0).unwrap();
    for allocate in [
        (|_| None) as AllocateBuffer,
        |_| Some(alloc::vec::Vec::new()),
        |n| Some(alloc::vec![0; n]),
    ] {
        let mut e =
            RustlsDevice::with_allocator(&DEVICE, || 1_780_000_000, |_| Area::Default, allocate);
        assert!(e.client_config(TlsStack::Rustls, pin, Some(root)).is_none());
        let config = e
            .client_config(TlsStack::Rustls, VerifyMode::Report, None)
            .unwrap();
        assert!(e.client_new(config, "example.com").is_none());
    }
}

#[test]
fn refuses_unsupported_policy_and_invalid_inputs() {
    let mut e = engine();
    let stack = TlsStack::Rustls;
    assert_eq!(e.default_stack(), 2);
    assert_eq!(TlsStack::from_i32(e.default_stack()), stack);
    assert!(e.server_config(stack, &[], "").is_none());
    assert!(e.server_new(0).is_none());
    assert!(
        e.client_config(stack, VerifyMode::SystemRoots, None)
            .is_none()
    );
    assert!(
        e.client_config(stack, VerifyMode::AcceptAny, None)
            .is_none()
    );
    assert!(
        e.client_config(stack, VerifyMode::PinnedCert, Some(b"bad"))
            .is_none()
    );
    assert!(
        e.client_config_alpn(stack, VerifyMode::Report, None, &[b""])
            .is_none()
    );
    assert!(
        e.client_config_alpn(stack, VerifyMode::Report, None, &[&[1; 256]])
            .is_none()
    );
    let bad = ClientIdentity {
        chain: b"bad",
        key: b"bad",
    };
    assert_eq!(e.check_identity(bad), Err(IdentityError::Certificate));
    e.set_version_range(TlsVersionRange {
        min: TlsVersion::Tls13,
        max: TlsVersion::Tls12,
    });
    assert!(e.client_config(stack, VerifyMode::Report, None).is_none());
}

#[cfg(target_arch = "x86_64")]
#[test]
fn handles_repeated_config_and_short_output_then_truncated_handshake() {
    let mut e = engine();
    let config = e
        .client_config(TlsStack::Rustls, VerifyMode::Report, None)
        .unwrap();
    assert_eq!(
        e.client_config(TlsStack::Rustls, VerifyMode::Report, None),
        Some(config)
    );
    assert!(e.client_new(config, "broken name").is_none());
    let t = e.client_new(config, "server.test").unwrap();
    assert_eq!(e.session_flags(t), 0);
    assert!(!e.export_keying_material(t, &mut [0; 16], b"label", None));
    assert_eq!(e.process(t), TlsState::Handshaking);
    let mut sent = 0;
    while e.wants_write(t) {
        assert_eq!(e.write_tls(t, &mut [0]), 1);
        sent += 1;
        assert!(sent <= 4096);
    }
    assert!(sent > 1216);
    assert_eq!(e.read_tls(t, &[22, 3]), 2);
    assert_eq!(e.process(t), TlsState::Handshaking);
    e.read_tls(t, &[]);
    assert_eq!(e.process(t), TlsState::Error);
    assert_eq!(e.read_plain(t, &mut [0]), PlainRead::Failed);
    assert_eq!(e.write_plain(t, b"x"), None);
    e.close(t);
    assert_eq!(e.process(t), TlsState::Error);
    assert_eq!(e.session_flags(t), 0);
    assert_eq!(e.client_new(config, "server.test"), Some(t));
}

#[cfg(target_arch = "x86_64")]
#[test]
fn system_issuers_are_lazy_and_allocation_scopes_restore_on_failure() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static SCOPE: AtomicUsize = AtomicUsize::new(0);
    static BUFFERS: AtomicUsize = AtomicUsize::new(0);
    fn select(area: Area) -> Area {
        match SCOPE.swap(area as usize, Ordering::Relaxed) {
            0 => Area::Default,
            1 => Area::Private,
            _ => unreachable!(),
        }
    }
    let mut e = RustlsDevice::with_allocator(
        &DEVICE,
        || 1_780_000_000,
        select,
        |capacity| {
            assert_eq!(SCOPE.load(Ordering::Relaxed), Area::Private as usize);
            BUFFERS.fetch_add(1, Ordering::Relaxed);
            Some(alloc::vec::Vec::with_capacity(capacity))
        },
    );
    e.set_system_roots(|_, _| panic!("looked up roots before receiving a certificate"));
    let cfg = e
        .client_config(TlsStack::Rustls, VerifyMode::SystemRoots, None)
        .unwrap();
    let t = e.client_new(cfg, "example.com").unwrap();
    assert!(BUFFERS.load(Ordering::Relaxed) != 0);
    assert_eq!(SCOPE.load(Ordering::Relaxed), Area::Default as usize);
    assert_eq!(e.process(t), TlsState::Handshaking);
    while e.wants_write(t) {
        assert!(e.write_tls(t, &mut [0; 333]) > 0);
    }
    e.read_tls(t, &[21, 3, 3, 0, 2, 2, 48]);
    assert_eq!(e.process(t), TlsState::Error);
    assert_eq!(e.peer_alert(t), Some(48));
    assert_eq!(e.session_flags(t), 0);
    e.close(t);
    assert_eq!(SCOPE.load(Ordering::Relaxed), Area::Default as usize);
}
