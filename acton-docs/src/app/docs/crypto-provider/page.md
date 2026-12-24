---
title: Crypto Provider
nextjs:
  metadata:
    title: Crypto Provider
    description: How acton-service selects the rustls CryptoProvider — aws-lc-rs is the default, with ring as an opt-in alternative. Includes FIPS guidance and migration notes.
---

acton-service uses Rustls for HTTPS, the `reqwest` HTTP client, the `sqlx`
PostgreSQL connector and the `tonic` gRPC stack. Pick one provider at compile
time. If your application installs a
[`CryptoProvider`](https://docs.rs/rustls/latest/rustls/crypto/struct.CryptoProvider.html)
before starting the service, acton-service keeps that choice.

## Default: aws-lc-rs

`crypto-aws-lc-rs` is enabled by default. It uses
[`aws-lc-rs`](https://crates.io/crates/aws-lc-rs), AWS's Rust bindings to
[AWS-LC](https://github.com/aws/aws-lc), which is a fork of BoringSSL
maintained for AWS production use.

It is the default because:

- **FIPS 140-3 capable.** `aws-lc-rs` exposes a `fips` feature that links the
  FIPS 140-3 validated AWS-LC module. `ring` has no FIPS validation. For
  FedRAMP, FISMA, or DoD workloads, this is the only viable path.
- **Ecosystem-aligned.** rustls 0.23+, tonic 0.14+, and sqlx 0.8+ all prefer
  `aws-lc-rs` when both providers are available.
- **Faster on server hardware.** AWS's tuned AES-GCM and ChaCha20 assembly
  outperforms `ring` by roughly 1.5–2× on x86_64 with AES-NI — a measurable
  win on a TLS-terminating service.
- **Maintained continuously.** A full-time AWS team funds AWS-LC with
  continuous fuzzing and audits.

## Opt-in: ring

Use `crypto-ring` if your target requires ring. Rustls
[deprecated the ring provider constructor in 0.23.48](https://github.com/rustls/rustls/releases/tag/v/0.23.48)
because ring lacks post-quantum support. This workspace tests ring with
Rustls 0.23.47. Applications can resolve newer compatible releases and may
see a deprecation warning when compiling this feature from source.

```toml
[dependencies]
acton-service = { version = "{% $version.acton %}", default-features = false, features = [
    "http",
    "observability",
    "crypto-ring",
] }
```

## Mutual exclusivity

Exactly one of `crypto-aws-lc-rs` or `crypto-ring` must be enabled. The
framework guards the invariant with a `compile_error!`:

```text
error: Features `crypto-aws-lc-rs` and `crypto-ring` are mutually exclusive.
       Enable exactly one rustls crypto provider.
```

If you disable default features without selecting a provider, you'll see:

```text
error: A rustls crypto provider is required.
       Enable `crypto-aws-lc-rs` (default) or `crypto-ring`.
```

## Bootstrapping at runtime

The service passes the installed provider to Rustls when it builds client
and server configurations and certificate verifiers. This keeps the provider
consistent when certificates or trust roots change.

The TLS listener installs the selected provider automatically. If your
binary uses TLS clients before starting the listener or has no listener,
call the bootstrap function from `main`.

```rust
use acton_service::crypto::ensure_default_crypto_provider;

fn main() {
    ensure_default_crypto_provider();
    // Start the application.
}
```

Repeated calls keep the same provider.

## FIPS 140-3

To use the FIPS-validated AWS-LC module, build with the `aws-lc-rs` crate's
`fips` feature enabled in your downstream binary. See the
[aws-lc-rs FIPS documentation](https://github.com/aws/aws-lc-rs/blob/main/aws-lc-rs/README.md#fips)
for build prerequisites (FIPS-validated module package and a supported host
triple). acton-service does not gate this behind its own feature; it simply
delegates to whichever build of `aws-lc-rs` Cargo resolves.

## A note on `cargo tree`

A dependency can bring its own TLS backend. For example, the SAML feature
uses AWS-LC for XML signatures on Linux x86_64 and aarch64 even when you
select `crypto-ring` for TLS. Run `cargo tree -i aws-lc-rs` with your
application's feature selection to see which dependencies use it.

## Related

- [TLS / HTTPS](/docs/tls) — configuring the HTTPS listener, mutual TLS, and certificate rotation
- [Feature Flags](/docs/feature-flags) — the full feature catalog
- [Production Checklist](/docs/production) — TLS setup at deployment time
- [Token Generation](/docs/token-generation) — PASETO/JWT crypto context
