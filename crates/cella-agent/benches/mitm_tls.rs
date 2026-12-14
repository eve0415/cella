//! Cost of the TLS setup behind a `MitmTlsCache` miss in `mitm.rs`.
//!
//! The proxy pays these once and reuses the result: a leaf is minted once per
//! new host, the CA key is parsed once per config, and each upstream
//! `ClientConfig` is built once per ALPN set.
//!
//! `cella-agent` is a binary crate, so this bench cannot call `mitm.rs`
//! directly. It runs the same code shapes against the same crates: parsing
//! the CA key, minting and signing a leaf for the host, building a rustls
//! `ServerConfig`, and building an upstream `ClientConfig` from the cached
//! native roots.

use std::sync::{Arc, LazyLock};

use rcgen::{CertificateParams, DnType, DnValue, IsCa, Issuer, KeyPair, SanType};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}

static PROVIDER: LazyLock<Arc<CryptoProvider>> =
    LazyLock::new(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));

static CA_KEY_PEM: LazyLock<String> = LazyLock::new(|| {
    let key = KeyPair::generate().expect("CA key");
    cella_network::ca::ca_certificate_params()
        .self_signed(&key)
        .expect("self-sign CA");
    key.serialize_pem()
});

static NATIVE_ROOTS: LazyLock<rustls::RootCertStore> = LazyLock::new(|| {
    let mut store = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = store.add(cert);
    }
    store
});

fn leaf_server_config(domain: &str, ca_key: &KeyPair) -> rustls::ServerConfig {
    let ca_params = cella_network::ca::ca_certificate_params();
    let issuer = Issuer::from_params(&ca_params, ca_key);
    let key = KeyPair::generate().expect("leaf key");
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::NoCa;
    params
        .distinguished_name
        .push(DnType::CommonName, DnValue::Utf8String(domain.to_owned()));
    params
        .subject_alt_names
        .push(SanType::DnsName(domain.to_owned().try_into().expect("SAN")));
    let cert = params.signed_by(&key, &issuer).expect("sign leaf");
    let cert_der = CertificateDer::from(cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    rustls::ServerConfig::builder_with_provider(Arc::clone(&PROVIDER))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .expect("server config")
}

/// What a leaf-cache miss pays for a new host: parse the CA key, then mint,
/// sign and wrap a leaf.
#[divan::bench]
fn server_config_mint() -> rustls::ServerConfig {
    let ca_key = KeyPair::from_pem(divan::black_box(&CA_KEY_PEM)).expect("parse CA key");
    leaf_server_config(divan::black_box("api.anthropic.com"), &ca_key)
}

/// The CA-key parse alone, paid once per config, to separate it from leaf
/// minting.
#[divan::bench]
fn ca_key_parse() -> KeyPair {
    KeyPair::from_pem(divan::black_box(&CA_KEY_PEM)).expect("parse CA key")
}

/// What building an upstream `ClientConfig` costs once per ALPN set:
/// deep-clone the native root store and build a fresh config.
#[divan::bench]
fn client_config_build() -> rustls::ClientConfig {
    let roots = divan::black_box(&*NATIVE_ROOTS).clone();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::clone(&PROVIDER))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config
}
