//! Rustls crypto provider bootstrap.
//!
//! Use the same [`CryptoProvider`] for TLS configuration, certificate verification
//! and key loading. Applications can install their own provider before
//! starting the service. Otherwise the service installs its selected default.
//!
//! [`ensure_default_crypto_provider`] installs the provider chosen at compile
//! time via the `crypto-aws-lc-rs` (default) or `crypto-ring` feature. It is
//! idempotent and safe to call from multiple places.
//!
//! [`CryptoProvider`]: rustls::crypto::CryptoProvider

use std::sync::Once;

#[cfg(feature = "tls")]
use crate::error::{Error, Result};
#[cfg(feature = "tls")]
use rustls::{ClientConfig, ConfigBuilder, ServerConfig, WantsVerifier};

static INIT: Once = Once::new();

/// Install the rustls default [`CryptoProvider`] selected at compile time.
///
/// With the `tls` feature, `tls::load_server_config` calls this automatically. Binaries that
/// drive `reqwest`, `sqlx`, or `tonic` TLS clients without going through the
/// framework's TLS listener should call this from `main` before issuing any
/// TLS request.
///
/// Idempotent: subsequent calls are no-ops.
///
/// [`CryptoProvider`]: rustls::crypto::CryptoProvider
pub fn ensure_default_crypto_provider() {
    INIT.call_once(|| {
        #[cfg(feature = "crypto-aws-lc-rs")]
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        #[cfg(feature = "crypto-ring")]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Preserve a provider installed by the application, including on reload.
#[cfg(feature = "tls")]
pub(crate) fn tls_provider() -> Result<std::sync::Arc<rustls::crypto::CryptoProvider>> {
    ensure_default_crypto_provider();
    rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .ok_or_else(|| Error::Tls("No rustls crypto provider is installed".into()))
}

#[cfg(feature = "tls")]
pub(crate) fn client_config_builder() -> Result<ConfigBuilder<ClientConfig, WantsVerifier>> {
    ClientConfig::builder_with_provider(tls_provider()?)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(format!("Configure client TLS versions: {e}")))
}

#[cfg(feature = "tls")]
pub(crate) fn server_config_builder() -> Result<ConfigBuilder<ServerConfig, WantsVerifier>> {
    ServerConfig::builder_with_provider(tls_provider()?)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(format!("Configure server TLS versions: {e}")))
}

/// Select the JWT provider enabled by the workspace even when a transitive
/// dependency enables another provider. Preserve an explicitly installed default.
#[cfg(feature = "jwt")]
pub(crate) fn ensure_jwt_crypto_provider() {
    let _ = jsonwebtoken::crypto::rust_crypto::DEFAULT_PROVIDER.install_default();
}
