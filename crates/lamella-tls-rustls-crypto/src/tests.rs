use super::*;
use rustls::{
    NamedGroup, SignatureAlgorithm, crypto::SecureRandom, pki_types::PrivateKeyDer,
    time_provider::TimeProvider,
};

static FAIL: Device = Device::new(
    |buf| {
        buf.fill(0x55);
        false
    },
    ExchangeStack::Caller,
);

#[test]
fn entropy_failure_aborts_every_group_and_erases_partial_output() {
    let mut sample = [0_u8; 32];
    assert!(FAIL.fill(&mut sample).is_err());
    assert!(sample.iter().all(|x| *x == 0));
    for group in FAIL.provider().kx_groups {
        assert!(group.start().is_err());
    }
}

#[test]
fn missing_time_is_not_a_clock() {
    assert!(Clock::new(|| 0).current_time().is_none());
    assert_eq!(Clock::new(|| 123).current_time().unwrap().as_secs(), 123);
}

#[test]
fn offered_groups_have_scratch_where_required() {
    let p = TEST.provider();
    let names = p
        .kx_groups
        .iter()
        .map(|g| g.name())
        .collect::<alloc::vec::Vec<_>>();
    let classical = [NamedGroup::X25519, NamedGroup::secp256r1];
    if cfg!(any(
        target_arch = "x86_64",
        all(target_arch = "arm", target_os = "none")
    )) {
        assert_eq!(names[0], NamedGroup::X25519MLKEM768);
        assert_eq!(&names[1..], classical);
    } else {
        assert_eq!(names, classical);
        for group in p.kx_groups {
            assert!(group.start().is_ok());
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn hybrid_is_first_and_the_classical_share_can_be_used_directly() {
    let p = TEST.provider();
    let h = p.kx_groups[0].start().unwrap();
    let x = p.kx_groups[1].start().unwrap();
    let (group, share) = h.hybrid_component().unwrap();
    assert_eq!(group, NamedGroup::X25519);
    assert_eq!(h.pub_key().len(), 1216);
    assert_eq!(share, &h.pub_key()[1184..]);
    let other = x.pub_key().to_vec();
    let expected = x.complete(share).unwrap();
    assert!(expected.secret_bytes() == h.complete_hybrid_component(&other).unwrap().secret_bytes());
}

static TEST: Device = Device::new(
    |bytes| {
        bytes.fill(0x1b);
        true
    },
    ExchangeStack::Caller,
);

#[cfg(target_arch = "x86_64")]
#[test]
fn rejects_malformed_hybrid_shares() {
    let hybrid = TEST.provider().kx_groups[0];
    assert!(hybrid.start().unwrap().complete(&[1; 1119]).is_err());
    assert!(hybrid.start().unwrap().complete(&[0; 1120]).is_err());
}

#[test]
fn rejects_malformed_and_noncontributory_classical_shares() {
    let groups = TEST.provider().kx_groups;
    let x = groups
        .iter()
        .find(|g| g.name() == NamedGroup::X25519)
        .unwrap();
    let p = groups
        .iter()
        .find(|g| g.name() == NamedGroup::secp256r1)
        .unwrap();
    assert!(x.start().unwrap().complete(&[0; 32]).is_err());
    assert!(x.start().unwrap().complete(&[1; 33]).is_err());
    assert!(p.start().unwrap().complete(&[2; 33]).is_err());
    let mut off_curve = [0; 65];
    off_curve[0] = 4;
    assert!(p.start().unwrap().complete(&off_curve).is_err());
}

#[test]
fn p256_shares_are_uncompressed_and_agree() {
    let group = TEST
        .provider()
        .kx_groups
        .into_iter()
        .find(|g| g.name() == NamedGroup::secp256r1)
        .unwrap();
    let a = group.start().unwrap();
    let b = group.start().unwrap();
    let share = a.pub_key().to_vec();
    assert_eq!(share[0], 4);
    let ab = a.complete(b.pub_key()).unwrap();
    let ba = b.complete(&share).unwrap();
    assert!(ab.secret_bytes() == ba.secret_bytes());
}

fn rsa_key() -> rsa::RsaPrivateKey {
    use rand_chacha::ChaCha20Rng;
    use rsa::rand_core::SeedableRng;

    rsa::RsaPrivateKey::new(&mut ChaCha20Rng::from_seed([9; 32]), 2048).unwrap()
}

/// The two encodings a PEM file holds an RSA key in, each cut `missing` bytes short.
fn rsa_encodings(key: &rsa::RsaPrivateKey, missing: usize) -> [PrivateKeyDer<'static>; 2] {
    use rsa::{pkcs1::EncodeRsaPrivateKey, pkcs8::EncodePrivateKey};

    let cut = |der: &[u8]| der[..der.len() - missing].to_vec();
    [
        PrivateKeyDer::Pkcs1(cut(key.to_pkcs1_der().unwrap().as_bytes()).into()),
        PrivateKeyDer::Pkcs8(cut(key.to_pkcs8_der().unwrap().as_bytes()).into()),
    ]
}

#[test]
fn an_rsa_client_key_loads_with_its_certificates_public_key() {
    use rsa::pkcs8::EncodePublicKey;

    let key = rsa_key();
    let public = key.to_public_key().to_public_key_der().unwrap();
    let keys = TEST.provider().key_provider;
    for der in rsa_encodings(&key, 0) {
        let loaded = keys.load_private_key(der).unwrap();
        assert_eq!(loaded.algorithm(), SignatureAlgorithm::RSA);
        assert_eq!(loaded.public_key().unwrap().as_ref(), public.as_bytes());
    }
    for der in rsa_encodings(&key, 1) {
        assert!(keys.load_private_key(der).is_err());
    }
}

#[cfg(not(feature = "rsa-client-keys"))]
#[test]
fn an_rsa_client_key_signs_nothing_without_the_feature() {
    for der in rsa_encodings(&rsa_key(), 0) {
        let loaded = TEST.provider().key_provider.load_private_key(der).unwrap();
        assert!(loaded.choose_scheme(crate::suites::RSA).is_none());
    }
}

#[cfg(feature = "rsa-client-keys")]
#[test]
fn rsa_client_signs_both_encodings_and_prefers_pss() {
    use rsa::{
        pkcs1::{EncodeRsaPrivateKey, EncodeRsaPublicKey},
        pkcs1v15::Pkcs1v15Sign,
    };
    use rustls::SignatureScheme;
    use sha2::{Digest, Sha256};

    let key = rsa_key();
    let public = key.to_public_key().to_pkcs1_der().unwrap();
    let private = key.to_pkcs1_der().unwrap();
    let der = || PrivateKeyDer::Pkcs1(private.as_bytes().to_vec().into());
    let p = TEST.provider();
    let client_key = p.key_provider.load_private_key(der()).unwrap();
    let algs = p.signature_verification_algorithms;
    let verify = |scheme, signature: &[u8]| {
        let (_, alg) = algs.mapping.iter().find(|(s, _)| *s == scheme).unwrap();
        assert!(
            alg[0]
                .verify_signature(public.as_bytes(), b"message", signature)
                .is_ok()
        );
        assert!(
            alg[0]
                .verify_signature(public.as_bytes(), b"modified", signature)
                .is_err()
        );
    };
    let pkcs = SignatureScheme::RSA_PKCS1_SHA256;
    let pss = SignatureScheme::RSA_PSS_SHA512;
    assert_eq!(
        client_key.choose_scheme(&[pkcs, pss]).unwrap().scheme(),
        pss
    );
    verify(
        pkcs,
        &key.sign(Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(b"message"))
            .unwrap(),
    );
    let unseeded = FAIL
        .provider()
        .key_provider
        .load_private_key(der())
        .unwrap();
    for scheme in [
        pkcs,
        SignatureScheme::RSA_PKCS1_SHA384,
        SignatureScheme::RSA_PKCS1_SHA512,
        SignatureScheme::RSA_PSS_SHA256,
        SignatureScheme::RSA_PSS_SHA384,
        SignatureScheme::RSA_PSS_SHA512,
    ] {
        let signer = client_key.choose_scheme(&[scheme]).unwrap();
        verify(scheme, &signer.sign(b"message").unwrap());
        assert!(
            unseeded
                .choose_scheme(&[scheme])
                .unwrap()
                .sign(b"message")
                .is_err()
        );
    }
}

#[test]
fn p256_client_signs_der_and_rejects_tampering() {
    use p256::{SecretKey, elliptic_curve::sec1::ToEncodedPoint, pkcs8::EncodePrivateKey};
    use rustls::SignatureScheme;

    let p = TEST.provider();
    let key = SecretKey::from_slice(&[11; 32]).unwrap();
    let public = key.public_key().to_encoded_point(false);
    let private = key.to_pkcs8_der().unwrap();
    let der = PrivateKeyDer::Pkcs8(private.as_bytes().to_vec().into());
    let key = p.key_provider.load_private_key(der).unwrap();
    let signer = key
        .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
        .unwrap();
    let sig = signer.sign(b"message").unwrap();
    let alg = p.signature_verification_algorithms.mapping[0].1[0];
    assert!(
        alg.verify_signature(public.as_bytes(), b"message", &sig)
            .is_ok()
    );
    assert!(
        alg.verify_signature(public.as_bytes(), b"modified", &sig)
            .is_err()
    );
}
