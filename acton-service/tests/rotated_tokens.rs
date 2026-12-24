//! Round-trip both token families on a current-thread Tokio runtime.
//! The actor publishes key snapshots. Synchronous token code must never
//! start its own runtime or call Tokio's block_in_place.
#![cfg(all(feature = "auth", feature = "turso"))]

use acton_reactive::prelude::ActonApp;
use acton_service::{
    auth::{
        key_rotation::{KeyManager, KeyRotationAgent, KeyRotationConfig, TursoKeyRotationStorage},
        PasetoGenerator, TokenGenerationConfig, TokenGenerator,
    },
    config::PasetoConfig,
    middleware::{Claims, PasetoAuth, TokenValidator},
};
use std::sync::Arc;

async fn round_trip<G, V>(
    generator: impl Fn(Option<Arc<KeyManager>>) -> G,
    validator: impl Fn(Arc<KeyManager>, std::path::PathBuf) -> V,
) where
    G: TokenGenerator,
    V: TokenValidator,
{
    let dir = tempfile::tempdir().unwrap();
    let db = libsql::Builder::new_local(dir.path().join("tokens.db"))
        .build()
        .await
        .unwrap();
    let storage = Arc::new(TursoKeyRotationStorage::new(Arc::new(db)));
    let rotation = KeyRotationConfig {
        enabled: true,
        ..Default::default()
    };
    let manager = Arc::new(KeyManager::new(storage.clone(), "tokens", rotation.clone()));
    let claims: Claims =
        serde_json::from_value(serde_json::json!({"sub":"test-user","exp":0})).unwrap();

    let legacy = generator(None).generate_token(&claims).unwrap();
    let issuer = generator(Some(manager.clone()));
    assert!(issuer.generate_token(&claims).is_err());

    let mut runtime = ActonApp::launch_async().await;
    KeyRotationAgent::spawn(
        &mut runtime,
        manager.as_ref().clone(),
        rotation.clone(),
        #[cfg(feature = "audit")]
        None,
    )
    .await
    .unwrap();
    let first = issuer.generate_token(&claims).unwrap();
    let material = manager.cached_signing_key().unwrap().unwrap().key_material;

    let legacy_path = dir.path().join("legacy.key");
    std::fs::write(&legacy_path, [7_u8; 32]).unwrap();
    let auth = validator(manager.clone(), legacy_path.clone());
    assert_eq!(auth.validate_token(&legacy).unwrap().sub, "test-user");
    assert_eq!(auth.validate_token(&first).unwrap().sub, "test-user");

    // A named key missing from this service must not fall through to the
    // static key even if its bytes happen to be identical.
    let other = Arc::new(KeyManager::new(
        storage.clone(),
        "elsewhere",
        rotation.clone(),
    ));
    let duplicate_path = dir.path().join("duplicate.key");
    std::fs::write(&duplicate_path, material).unwrap();
    let foreign = validator(other, duplicate_path);
    assert!(foreign.validate_token(&first).is_err());
    assert!(foreign.validate_token_async(&first).await.is_err());

    let peer = Arc::new(KeyManager::new(storage, "tokens", rotation));
    peer.refresh_cache().await.unwrap();
    let second_instance = validator(peer, legacy_path);
    manager.rotate().await.unwrap();
    let second = issuer.generate_token(&claims).unwrap();
    assert_eq!(auth.validate_token(&first).unwrap().sub, "test-user");
    assert_eq!(auth.validate_token(&second).unwrap().sub, "test-user");
    assert!(second_instance.validate_token(&second).is_err());
    assert_eq!(
        second_instance
            .validate_token_async(&second)
            .await
            .unwrap()
            .sub,
        "test-user"
    );

    runtime.shutdown_all().await.unwrap();
    assert!(issuer.generate_token(&claims).is_err());
    assert!(auth.validate_token(&second).is_err());
}

#[tokio::test]
async fn paseto_uses_the_authenticated_footer_across_rotations() {
    round_trip(
        |manager| {
            let generator =
                PasetoGenerator::with_symmetric_key([7; 32], TokenGenerationConfig::default());
            match manager {
                Some(km) => generator.with_key_manager(km),
                None => generator,
            }
        },
        |manager, key_path| {
            PasetoAuth::new(&PasetoConfig {
                key_path,
                ..Default::default()
            })
            .unwrap()
            .with_key_manager(manager)
        },
    )
    .await;
}

#[cfg(feature = "jwt")]
#[tokio::test]
async fn jwt_uses_the_named_verification_key_across_rotations() {
    use acton_service::{
        auth::{config::JwtGenerationConfig, JwtGenerator},
        config::JwtConfig,
        middleware::JwtAuth,
    };
    let key = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(key.path(), [7_u8; 32]).unwrap();
    round_trip(
        |manager| {
            let generator = JwtGenerator::new(
                &JwtGenerationConfig {
                    private_key_path: key.path().to_owned(),
                    algorithm: "HS256".into(),
                    issuer: None,
                    audience: None,
                },
                &TokenGenerationConfig::default(),
            )
            .unwrap();
            match manager {
                Some(km) => generator.with_key_manager(km),
                None => generator,
            }
        },
        |manager, public_key_path| {
            JwtAuth::new(&JwtConfig {
                public_key_path,
                algorithm: "HS256".into(),
                issuer: None,
                audience: None,
                public_paths: Vec::new(),
            })
            .unwrap()
            .with_key_manager(manager)
        },
    )
    .await;
}
