//! Regression test for the rustls crypto provider bootstrap.

#![cfg(feature = "tls")]

use std::sync::Arc;

use acton_service::crypto::ensure_default_crypto_provider;
use tokio_rustls::rustls::{crypto::CryptoProvider, ServerConfig};

#[test]
fn repeated_bootstrap_preserves_a_usable_provider() {
    ensure_default_crypto_provider();
    let first = CryptoProvider::get_default().expect("provider installed");
    ensure_default_crypto_provider();
    let second = CryptoProvider::get_default().expect("provider still installed");
    assert!(Arc::ptr_eq(first, second));
    ServerConfig::builder_with_provider(Arc::clone(second))
        .with_safe_default_protocol_versions()
        .expect("server TLS versions")
        .with_no_client_auth();
}
