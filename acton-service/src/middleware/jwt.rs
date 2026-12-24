//! JWT authentication middleware (requires `jwt` feature)

use axum::{
    body::Body,
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};

#[cfg(feature = "auth")]
use jsonwebtoken::decode_header;
use std::{fs, sync::Arc};

use super::token::TokenRevocation;

use super::token::{extract_token, Claims, TokenValidator};
use crate::{config::JwtConfig, error::Error};

#[cfg(feature = "auth")]
use crate::auth::key_rotation::manager::KeyManager;

/// JWT authentication middleware state
///
/// With rotation enabled, a key ID in the JWT header selects one
/// active or draining key. Only tokens without a key ID use the static key.
#[derive(Clone)]
pub struct JwtAuth {
    decoding_key: Arc<DecodingKey>,
    validation: Validation,
    revocation: Option<Arc<dyn TokenRevocation>>,
    #[cfg(feature = "auth")]
    key_manager: Option<Arc<KeyManager>>,
    /// Path prefixes that bypass token authentication.
    public_paths: Arc<[String]>,
    optional_auth: Option<fn(&http::Method, &str) -> bool>,
}

impl JwtAuth {
    /// Create a new JWT authentication middleware
    pub fn new(config: &JwtConfig) -> Result<Self, Error> {
        // Read the public key file
        let public_key = fs::read(&config.public_key_path).map_err(|e| {
            let path_display = config.public_key_path.display().to_string();
            Error::Config(Box::new(figment::Error::from(format!(
                "Failed to read JWT public key from path '{}'\n\n\
                Troubleshooting:\n\
                1. Verify the file exists: ls -la {}\n\
                2. Check file permissions (must be readable)\n\
                3. Verify the path is correct in configuration\n\
                4. For RS256/ES256: Use PEM format public key\n\
                5. For HS256: Use raw secret file\n\n\
                Error: {}",
                path_display, path_display, e
            ))))
        })?;

        // Parse the algorithm
        let algorithm = match config.algorithm.to_uppercase().as_str() {
            "RS256" => Algorithm::RS256,
            "RS384" => Algorithm::RS384,
            "RS512" => Algorithm::RS512,
            "ES256" => Algorithm::ES256,
            "ES384" => Algorithm::ES384,
            "HS256" => Algorithm::HS256,
            "HS384" => Algorithm::HS384,
            "HS512" => Algorithm::HS512,
            alg => {
                return Err(Error::Config(Box::new(figment::Error::from(format!(
                    "Unsupported JWT algorithm: {}",
                    alg
                )))))
            }
        };

        // Create decoding key based on algorithm
        let decoding_key = match algorithm {
            Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512 => {
                DecodingKey::from_rsa_pem(&public_key)?
            }
            Algorithm::ES256 | Algorithm::ES384 => DecodingKey::from_ec_pem(&public_key)?,
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
                DecodingKey::from_secret(&public_key)?
            }
            _ => {
                return Err(Error::Config(Box::new(figment::Error::from(format!(
                    "Unsupported algorithm: {:?}",
                    algorithm
                )))))
            }
        };

        // Create validation rules
        let mut validation = Validation::new(algorithm);
        if let Some(issuer) = &config.issuer {
            validation.set_issuer(&[issuer]);
        }
        if let Some(audience) = &config.audience {
            validation.set_audience(&[audience]);
        }

        Ok(Self {
            decoding_key: Arc::new(decoding_key),
            validation,
            revocation: None,
            #[cfg(feature = "auth")]
            key_manager: None,
            public_paths: config.public_paths.clone().into(),
            optional_auth: None,
        })
    }

    /// Permit absent credentials when the application predicate matches.
    ///
    /// Matching requests continue without claims; downstream authorization must
    /// enforce anonymous access. A present `Authorization` header is always
    /// validated unless an existing public-path, infrastructure, or verified
    /// mTLS caller bypass applies.
    pub fn with_optional_auth(mut self, predicate: fn(&http::Method, &str) -> bool) -> Self {
        self.optional_auth = Some(predicate);
        self
    }

    /// Set the token revocation checker
    ///
    /// This allows the middleware to check if tokens have been revoked.
    /// Typically used with `RedisTokenRevocation` from the revocation module.
    pub fn with_revocation<R: TokenRevocation + 'static>(mut self, revocation: R) -> Self {
        self.revocation = Some(Arc::new(revocation));
        self
    }

    /// Install a shared revocation provider used by both HTTP and gRPC.
    pub fn with_shared_revocation(mut self, revocation: Arc<dyn TokenRevocation>) -> Self {
        self.revocation = Some(revocation);
        self
    }

    /// Set the key manager for key rotation support
    ///
    /// Named tokens require an unexpired key from the service's rotation
    /// set. The static key remains available for legacy, unnamed tokens.
    #[cfg(feature = "auth")]
    pub fn with_key_manager(mut self, key_manager: Arc<KeyManager>) -> Self {
        self.key_manager = Some(key_manager);
        self
    }

    /// Middleware function to validate JWT and inject claims
    pub async fn middleware(
        State(auth): State<Self>,
        mut request: Request<Body>,
        next: Next,
    ) -> Result<Response, Error> {
        // CORS preflight requests carry no credentials by spec — pass through
        // so the downstream CorsLayer can respond with the appropriate
        // Access-Control-Allow-* headers.
        if request.method() == http::Method::OPTIONS {
            return Ok(next.run(request).await);
        }

        // Skip authentication for infrastructure endpoints and configured public paths
        let path = request.uri().path();
        if path == "/health"
            || path == "/ready"
            || path.starts_with("/swagger-ui")
            || path.starts_with("/api-docs")
            || auth
                .public_paths
                .iter()
                .any(|p| path.starts_with(p.as_str()))
        {
            return Ok(next.run(request).await);
        }

        // Absence is distinct from malformed or invalid supplied credentials.
        if !request.headers().contains_key(http::header::AUTHORIZATION)
            && auth
                .optional_auth
                .is_some_and(|predicate| predicate(request.method(), path))
        {
            return Ok(next.run(request).await);
        }

        // A caller admitted on a verified, allowlisted client certificate under
        // `[caller_auth].mode = "mtls-or-bearer"` has already proved who it is,
        // by a stronger credential than a token. Demanding a token as well
        // would make that mode impossible to cut over to, which is its entire
        // purpose. Only `mtls-or-bearer` waives the token; under `mtls` the
        // certificate is an additional requirement, not a substitute.
        #[cfg(feature = "tls")]
        if crate::caller_auth::bearer_waived(request.extensions()) {
            return Ok(next.run(request).await);
        }

        // Build audit source info before validation. Prefers the RequestContext
        // extension so failures still carry the peer IP and generated request ID;
        // falls back to headers for hand-wired routers.
        #[cfg(feature = "audit")]
        let audit_source = crate::middleware::request_context::audit_source_for_request(&request);

        #[cfg(feature = "audit")]
        let audit_logger = request
            .extensions()
            .get::<crate::audit::AuditLogger>()
            .cloned();

        // Extract token from headers
        let token = match extract_token(request.headers()) {
            Ok(t) => t,
            Err(e) => {
                #[cfg(feature = "audit")]
                if let Some(ref logger) = audit_logger {
                    if logger.config().audit_auth_events {
                        logger
                            .log(
                                crate::audit::event::AuditEvent::new(
                                    crate::audit::event::AuditEventKind::AuthTokenMissing,
                                    crate::audit::event::AuditSeverity::Informational,
                                    logger.service_name().to_string(),
                                )
                                .with_source(audit_source)
                                .with_http(
                                    request.method().to_string(),
                                    request.uri().path().to_string(),
                                    Some(401),
                                    None,
                                )
                                .with_metadata(
                                    serde_json::json!({"reason": "bearer_token_missing"}),
                                ),
                            )
                            .await;
                    }
                }
                return Err(e);
            }
        };

        // Validate token and extract claims
        let claims = match auth.validate_token_async(&token).await {
            Ok(c) => c,
            Err(e) => {
                #[cfg(feature = "audit")]
                if let Some(ref logger) = audit_logger {
                    if logger.config().audit_auth_events {
                        logger
                            .log(
                                crate::audit::event::AuditEvent::new(
                                    crate::audit::event::AuditEventKind::AuthTokenInvalid,
                                    crate::audit::event::AuditSeverity::Warning,
                                    logger.service_name().to_string(),
                                )
                                .with_source(audit_source)
                                .with_http(
                                    request.method().to_string(),
                                    request.uri().path().to_string(),
                                    Some(401),
                                    None,
                                )
                                .with_metadata(
                                    serde_json::json!({"reason": "bearer_token_invalid"}),
                                ),
                            )
                            .await;
                    }
                }
                return Err(e);
            }
        };

        // Enforce both token and subject revocation before publishing claims.
        if let Some(revocation) = &auth.revocation {
            if revocation.check_claims(&claims).await? {
                #[cfg(feature = "audit")]
                if let Some(ref logger) = audit_logger {
                    if logger.config().audit_auth_events {
                        let mut source = audit_source.clone();
                        source.subject = Some(claims.sub.clone());
                        let event = crate::audit::event::AuditEvent::new(
                                crate::audit::event::AuditEventKind::AuthTokenRevoked,
                                crate::audit::event::AuditSeverity::Warning,
                                logger.service_name().to_string(),
                            )
                            .with_source(source)
                            .with_http(
                                request.method().to_string(),
                                request.uri().path().to_string(),
                                Some(401),
                                None,
                            )
                            .with_metadata(
                                serde_json::json!({ "jti": claims.jti, "reason": "bearer_token_revoked" }),
                            );
                        logger.log(event).await;
                    }
                }
                return Err(Error::Unauthorized("Token has been revoked".to_string()));
            }
        }

        // Emit successful auth audit event
        #[cfg(feature = "audit")]
        if let Some(ref logger) = audit_logger {
            if logger.config().audit_auth_events {
                let mut source = audit_source;
                source.subject = Some(claims.sub.clone());
                let event = crate::audit::event::AuditEvent::new(
                    crate::audit::event::AuditEventKind::AuthTokenValidated,
                    crate::audit::event::AuditSeverity::Notice,
                    logger.service_name().to_string(),
                )
                .with_source(source)
                .with_http(
                    request.method().to_string(),
                    request.uri().path().to_string(),
                    None,
                    None,
                );
                logger.log(event).await;
            }
        }

        // Inject claims into request extensions
        request.extensions_mut().insert(claims);

        Ok(next.run(request).await)
    }
}

#[async_trait::async_trait]
impl TokenValidator for JwtAuth {
    async fn check_revocation(&self, claims: &Claims) -> Result<(), Error> {
        if let Some(revocation) = &self.revocation {
            if revocation.check_claims(claims).await? {
                return Err(Error::Unauthorized("Token has been revoked".into()));
            }
        }
        Ok(())
    }

    fn validate_token(&self, token: &str) -> Result<Claims, Error> {
        #[cfg(feature = "auth")]
        if let Some(manager) = &self.key_manager {
            if let Some(kid) = decode_header(token)?.kid {
                let key = manager
                    .cached_verification_key(&kid)?
                    .ok_or_else(|| Error::Unauthorized("unknown or retired signing key".into()))?;
                return self.verify(token, Some(&key.key_material));
            }
        }
        self.verify(token, None)
    }

    #[cfg(feature = "auth")]
    async fn validate_token_async(&self, token: &str) -> Result<Claims, Error> {
        if let Some(manager) = &self.key_manager {
            if let Some(kid) = decode_header(token)?.kid {
                let key = manager
                    .get_verification_key(&kid)
                    .await?
                    .ok_or_else(|| Error::Unauthorized("unknown or retired signing key".into()))?;
                return self.verify(token, Some(&key.key_material));
            }
        }
        self.verify(token, None)
    }
}

impl JwtAuth {
    fn verify(&self, token: &str, key_bytes: Option<&[u8]>) -> Result<Claims, Error> {
        crate::crypto::ensure_jwt_crypto_provider();
        let rotated;
        let decoding_key = if let Some(bytes) = key_bytes {
            if self.validation.algorithms.as_slice() != [Algorithm::HS256] {
                return Err(Error::Internal("JWT key rotation requires HS256".into()));
            }
            rotated = DecodingKey::from_secret(bytes).map_err(|e| Error::Jwt(Box::new(e)))?;
            &rotated
        } else {
            &self.decoding_key
        };
        Ok(decode::<Claims>(token, decoding_key, &self.validation)?.claims)
    }
}
