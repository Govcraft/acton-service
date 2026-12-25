//! SP-initiated SAML round trip against an in-process identity provider.
//!
//! `saml-rs` ships an IdP role, so the whole exchange runs without a network:
//! the SP under test issues a signed `AuthnRequest`, the IdP consumes it and
//! signs a `Response`, and the SP validates that at its ACS. The negative
//! cases each corrupt exactly one property the acceptance criteria name
//! (signature, validity window, audience, replay) and assert the SP rejects
//! the response for that reason and no other.

#![cfg(feature = "saml")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use acton_service::auth::saml::{
    InMemorySamlStore, SamlAuthError, SamlConfig, SamlLoginDelivery, SamlRejection,
    SamlRequestBinding, SamlServiceProvider,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use saml_rs::{
    AssertionEncryptionPolicy, AttributeNameFormat, Attributes, AuthnRequest, CertificatePem,
    Credentials, EntityId, FormField, IdentityProvider, IdpConfig, IdpValidationPolicy,
    InMemoryReplayCache, Inbound, MetadataTrustPolicy, NameId, PrivateKeyPem, SpDescriptor,
    SsoAssertion, SsoEndpoint, X509Credential, XmlPolicy,
};

const SP_ENTITY_ID: &str = "https://sp.example.test/saml/metadata";
const ACS_URL: &str = "https://sp.example.test/saml/acs";
const IDP_ENTITY_ID: &str = "https://idp.example.test/metadata";
const IDP_SSO_URL: &str = "https://idp.example.test/sso";

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/saml")
        .join(name)
}

fn pem(name: &str) -> String {
    std::fs::read_to_string(fixture(name)).expect("fixture exists")
}

fn toml_path(path: &Path) -> toml::Value {
    toml::Value::String(path.to_string_lossy().into_owned())
}

/// An identity provider whose metadata has been written to disk for the SP.
struct TestIdp {
    idp: IdentityProvider,
    metadata_file: tempfile::NamedTempFile,
}

impl TestIdp {
    fn new(issuance_lifetime: Duration) -> Self {
        Self::build(issuance_lifetime, false)
    }

    /// An identity provider that encrypts assertions to the SP's certificate.
    fn encrypting() -> Self {
        Self::build(Duration::from_secs(300), true)
    }

    fn build(issuance_lifetime: Duration, encrypt_assertions: bool) -> Self {
        let mut xml = XmlPolicy::default();
        if encrypt_assertions {
            xml.encryption.assertions = AssertionEncryptionPolicy::EncryptAssertions;
        }
        let config = IdpConfig::builder(
            EntityId::try_new(IDP_ENTITY_ID).unwrap(),
            SsoEndpoint::redirect(IDP_SSO_URL).unwrap(),
        )
        .sso_endpoint(SsoEndpoint::post(IDP_SSO_URL).unwrap())
        .credentials(Credentials::signing(
            CertificatePem::new(pem("idp.cert.pem")),
            PrivateKeyPem::new(pem("idp.key.pem")),
        ))
        .validation(IdpValidationPolicy::default().require_signed_authn_requests())
        .issuance_lifetime(issuance_lifetime)
        .xml(xml)
        .build()
        .expect("idp config");
        let idp = IdentityProvider::new(config);
        let metadata_file = tempfile::NamedTempFile::new().expect("tempfile");
        std::fs::write(metadata_file.path(), idp.metadata_xml()).expect("write metadata");
        Self { idp, metadata_file }
    }

    /// Act on the SP's redirect and produce the form the browser would post
    /// to the ACS.
    fn respond(
        &self,
        sp: &SamlServiceProvider,
        redirect_url: &str,
        name_id: &str,
    ) -> Vec<(String, String)> {
        let query = redirect_url
            .split_once('?')
            .map(|(_, q)| q)
            .expect("query string");
        let assertion = SsoAssertion::new(NameId::email_address(name_id), SystemTime::now());
        self.respond_to(sp, Inbound::redirect(query), assertion)
    }

    fn respond_to(
        &self,
        sp: &SamlServiceProvider,
        request: Inbound<AuthnRequest>,
        assertion: SsoAssertion,
    ) -> Vec<(String, String)> {
        let descriptor = SpDescriptor::from_metadata_xml(
            EntityId::try_new(SP_ENTITY_ID).unwrap(),
            sp.metadata_xml(),
            MetadataTrustPolicy::Unverified,
        )
        .expect("sp metadata");
        let app = self.idp.service_provider(&descriptor);
        let mut replay_cache = InMemoryReplayCache::new();
        let received = app
            .receive_login(Duration::from_secs(300))
            .inbound(request, &mut replay_cache)
            .expect("idp accepts the request");
        let outbound = app
            .respond_login(&received, assertion)
            .post()
            .expect("idp responds");
        outbound
            .post_form()
            .expect("post form")
            .fields()
            .iter()
            .map(|field| (field.name().to_owned(), field.value().to_owned()))
            .collect()
    }
}

fn sp_config(idp: &TestIdp, entity_id: &str, clock_skew_secs: u64) -> SamlConfig {
    sp_config_with(idp, entity_id, clock_skew_secs, "")
}

/// SP configured to decrypt assertions with its own key. The software-RSA
/// opt-in only applies to the RustCrypto backend.
fn decrypting_sp_config(idp: &TestIdp) -> SamlConfig {
    sp_config_with(
        idp,
        SP_ENTITY_ID,
        60,
        &format!(
            "decryption_key_path = {}\nallow_software_rsa_decryption = true",
            toml_path(&fixture("sp.key.pem"))
        ),
    )
}

fn sp_config_with(idp: &TestIdp, entity_id: &str, clock_skew_secs: u64, extra: &str) -> SamlConfig {
    toml::from_str(&format!(
        r#"
        entity_id = "{entity_id}"
        acs_url = "{ACS_URL}"
        signing_key_path = {key}
        certificate_path = {cert}
        name_id_format = "email-address"
        clock_skew_secs = {clock_skew_secs}
        {extra}
        [idp]
        entity_id = "{IDP_ENTITY_ID}"
        metadata_path = {metadata}
        [attributes]
        default_roles = ["employee"]
        "#,
        key = toml_path(&fixture("sp.key.pem")),
        cert = toml_path(&fixture("sp.cert.pem")),
        metadata = toml_path(idp.metadata_file.path()),
    ))
    .expect("config parses")
}

#[test]
fn signed_config_paths_preserve_windows_backslashes_and_quotes() {
    for path in [
        r"D:\a\acton-service\tests\fixtures\saml\sp.key.pem",
        r"C:\Users\Runner Admin\AppData\Local\Temp\.tmpMetadata",
        "C:\\certs\\\"quoted name\"\\sp.cert.pem",
    ] {
        let document = format!("path = {}", toml_path(Path::new(path)));
        let parsed: toml::Value = toml::from_str(&document).expect("path document parses");
        assert_eq!(parsed["path"].as_str(), Some(path));
    }
}

async fn redirect_url(sp: &SamlServiceProvider, relay_state: Option<&str>) -> String {
    let request = sp.begin_login(relay_state).await.expect("login starts");
    match request.delivery {
        SamlLoginDelivery::Redirect { url } => url,
        SamlLoginDelivery::PostForm { .. } => panic!("expected redirect binding"),
    }
}

fn rejection(error: SamlAuthError) -> SamlRejection {
    match error {
        SamlAuthError::Rejected { reason, .. } => reason,
        other => panic!("expected a rejection, got {other}"),
    }
}

fn response_xml(fields: &[(String, String)]) -> String {
    let encoded = fields
        .iter()
        .find(|(name, _)| name == "SAMLResponse")
        .map(|(_, value)| value.as_str())
        .expect("SAMLResponse");
    String::from_utf8(STANDARD.decode(encoded).expect("base64")).expect("utf8")
}

fn with_response_xml(mut fields: Vec<(String, String)>, xml: &str) -> Vec<(String, String)> {
    for (name, value) in &mut fields {
        if name == "SAMLResponse" {
            *value = STANDARD.encode(xml.as_bytes());
        }
    }
    fields
}

#[tokio::test]
async fn signed_response_round_trips_into_claims() {
    let idp = TestIdp::new(Duration::from_secs(300));
    let sp =
        SamlServiceProvider::from_config_in_memory(&sp_config(&idp, SP_ENTITY_ID, 60)).expect("sp");

    assert!(sp.metadata_xml().contains(SP_ENTITY_ID));
    assert!(sp.metadata_xml().contains("AuthnRequestsSigned=\"true\""));
    assert!(sp.metadata_xml().contains("WantAssertionsSigned=\"true\""));
    assert_eq!(sp.idp_entity_id(), IDP_ENTITY_ID);

    let url = redirect_url(&sp, Some("/dashboard")).await;
    assert!(url.starts_with(IDP_SSO_URL));
    assert!(url.contains("SAMLRequest="));
    assert!(url.contains("Signature="));

    let fields = idp.respond(&sp, &url, "alice@example.test");
    let login = sp.finish_login(fields).await.expect("login completes");

    assert_eq!(login.name_id, "alice@example.test");
    assert_eq!(login.issuer, IDP_ENTITY_ID);
    assert_eq!(login.relay_state.as_deref(), Some("/dashboard"));
    assert_eq!(login.claims.sub, "saml:alice@example.test");
    assert_eq!(login.claims.email.as_deref(), Some("alice@example.test"));
    assert_eq!(login.claims.roles, ["employee"]);
    assert_eq!(login.claims.iss.as_deref(), Some(IDP_ENTITY_ID));
    assert!(login.claims.exp > chrono::Utc::now().timestamp());
    assert_eq!(
        login
            .claims
            .custom_claim("authentication_method")
            .and_then(serde_json::Value::as_str),
        Some("saml")
    );
}

#[tokio::test]
async fn unsigned_requests_require_agreement_with_identity_provider_metadata() {
    let idp = TestIdp::new(Duration::from_secs(300));
    let mut config = sp_config(&idp, SP_ENTITY_ID, 60);
    config.sign_authn_requests = false;
    let sp = SamlServiceProvider::from_config_in_memory(&config).expect("sp");
    assert!(matches!(
        sp.begin_login(None).await,
        Err(SamlAuthError::Protocol(_))
    ));

    let unsigned = idp.idp.metadata_xml().replace(
        "WantAuthnRequestsSigned=\"true\"",
        "WantAuthnRequestsSigned=\"false\"",
    );
    std::fs::write(idp.metadata_file.path(), unsigned).expect("write metadata");
    let sp = SamlServiceProvider::from_config_in_memory(&config).expect("sp");
    let url = redirect_url(&sp, None).await;
    assert!(!url.contains("Signature="));
    config.sign_authn_requests = true;
    let sp = SamlServiceProvider::from_config_in_memory(&config).expect("sp");
    assert!(matches!(
        sp.begin_login(None).await,
        Err(SamlAuthError::Protocol(_))
    ));
}

#[tokio::test]
async fn signed_post_preserves_attributes_and_limits_claims_to_the_session() {
    let idp = TestIdp::new(Duration::from_secs(300));
    let mut config = sp_config(&idp, SP_ENTITY_ID, 60);
    config.request_binding = SamlRequestBinding::Post;
    let sp = SamlServiceProvider::from_config_in_memory(&config).expect("sp");
    let request = sp.begin_login(None).await.expect("login starts");
    let SamlLoginDelivery::PostForm { action, fields } = request.delivery else {
        panic!("expected POST binding");
    };
    assert_eq!(action, IDP_SSO_URL);
    let form = fields
        .into_iter()
        .map(|(key, value)| FormField::new(key, value))
        .collect();
    let now = SystemTime::now();
    let deadline = now + Duration::from_secs(90);
    let assertion = SsoAssertion::new(NameId::email_address("alice@example.test"), now)
        .attributes(Attributes::new([
            AttributeNameFormat::Basic.text("groups", ["team", "staff"])
        ]))
        .session_not_on_or_after(deadline);
    let fields = idp.respond_to(&sp, Inbound::post(form), assertion);
    let login = sp.finish_login(fields).await.expect("login completes");
    assert_eq!(login.attributes["groups"], ["team", "staff"]);
    assert_eq!(
        login.claims.exp,
        chrono::DateTime::<chrono::Utc>::from(deadline).timestamp()
    );
}

#[tokio::test]
async fn relay_state_must_match_even_when_absent_or_empty() {
    let idp = TestIdp::new(Duration::from_secs(300));
    let sp =
        SamlServiceProvider::from_config_in_memory(&sp_config(&idp, SP_ENTITY_ID, 60)).expect("sp");
    for (sent, returned) in [
        (None, Some("/extra")),
        (Some(""), None),
        (Some("/user"), Some("/changed")),
    ] {
        let url = redirect_url(&sp, sent).await;
        let mut fields = idp.respond(&sp, &url, "alice@example.test");
        fields.retain(|(name, _)| name != "RelayState");
        if let Some(value) = returned {
            fields.push(("RelayState".to_owned(), value.to_owned()));
        }
        let error = sp
            .finish_login(fields)
            .await
            .expect_err("RelayState mismatch");
        assert_eq!(rejection(error), SamlRejection::RequestMismatch);
    }
}

#[test]
fn pinned_metadata_requires_the_publishers_signature() {
    let idp = TestIdp::new(Duration::from_secs(300));
    let mut config = sp_config(&idp, SP_ENTITY_ID, 60);
    config.idp.metadata_signing_certificate_path = Some(fixture("idp.cert.pem"));
    SamlServiceProvider::from_config_in_memory(&config).expect_err("unsigned metadata");
    let publisher = X509Credential::new(
        CertificatePem::new(pem("idp.cert.pem")),
        PrivateKeyPem::new(pem("idp.key.pem")),
    );
    let signed = idp
        .idp
        .signed_metadata_xml(&publisher)
        .expect("sign metadata");
    std::fs::write(idp.metadata_file.path(), signed).expect("write metadata");
    SamlServiceProvider::from_config_in_memory(&config).expect("pinned signing certificate");
    config.idp.metadata_signing_certificate_path = Some(fixture("sp.cert.pem"));
    SamlServiceProvider::from_config_in_memory(&config).expect_err("wrong signing certificate");
}

#[cfg(saml_backend_rustcrypto)]
#[test]
fn rustcrypto_decryption_still_requires_explicit_opt_in() {
    let idp = TestIdp::encrypting();
    let mut config = decrypting_sp_config(&idp);
    config.allow_software_rsa_decryption = false;
    let error = SamlServiceProvider::from_config_in_memory(&config).expect_err("missing opt-in");
    assert!(
        error.to_string().contains("allow_software_rsa_decryption"),
        "{error}"
    );
}

#[tokio::test]
async fn encrypted_assertion_is_decrypted_and_validated() {
    let idp = TestIdp::encrypting();
    let sp = SamlServiceProvider::from_config_in_memory(&decrypting_sp_config(&idp)).expect("sp");
    assert!(sp.metadata_xml().contains("use=\"encryption\""));

    let url = redirect_url(&sp, None).await;
    let fields = idp.respond(&sp, &url, "alice@example.test");
    let xml = response_xml(&fields);
    assert!(
        xml.contains("EncryptedAssertion"),
        "IdP must have encrypted the assertion"
    );
    assert!(
        !xml.contains("alice@example.test"),
        "NameID must not travel in the clear"
    );

    let login = sp
        .finish_login(fields)
        .await
        .expect("encrypted login completes");
    assert_eq!(login.name_id, "alice@example.test");
    assert_eq!(login.claims.sub, "saml:alice@example.test");
}

#[tokio::test]
async fn tampered_response_fails_signature_verification() {
    let idp = TestIdp::new(Duration::from_secs(300));
    let sp =
        SamlServiceProvider::from_config_in_memory(&sp_config(&idp, SP_ENTITY_ID, 60)).expect("sp");

    let url = redirect_url(&sp, None).await;
    let fields = idp.respond(&sp, &url, "alice@example.test");
    let xml = response_xml(&fields);
    assert!(xml.contains("alice@example.test"));
    let forged = with_response_xml(
        fields,
        &xml.replace("alice@example.test", "mallory@example.test"),
    );

    let error = sp
        .finish_login(forged)
        .await
        .expect_err("forged response must fail");
    assert_eq!(rejection(error), SamlRejection::InvalidSignature);
}

#[tokio::test]
async fn expired_assertion_is_rejected() {
    // A one-second issuance window and no clock skew: by the time the
    // response reaches the ACS its Conditions and bearer window have passed.
    let idp = TestIdp::new(Duration::from_secs(1));
    let sp =
        SamlServiceProvider::from_config_in_memory(&sp_config(&idp, SP_ENTITY_ID, 0)).expect("sp");

    let url = redirect_url(&sp, None).await;
    let fields = idp.respond(&sp, &url, "alice@example.test");
    tokio::time::sleep(Duration::from_millis(2100)).await;

    let error = sp
        .finish_login(fields)
        .await
        .expect_err("expired response must fail");
    assert_eq!(rejection(error), SamlRejection::Expired);
}

#[tokio::test]
async fn assertion_for_another_audience_is_rejected() {
    // Two SPs share one pending store, so the second can look up a login the
    // first started. The IdP addressed the assertion to the first SP's
    // entityID; the second must refuse it on AudienceRestriction alone.
    let idp = TestIdp::new(Duration::from_secs(300));
    let store = Arc::new(InMemorySamlStore::new());
    let intended = SamlServiceProvider::from_config(
        &sp_config(&idp, SP_ENTITY_ID, 60),
        store.clone(),
        store.clone(),
    )
    .expect("intended sp");
    let other = SamlServiceProvider::from_config(
        &sp_config(&idp, "https://other.example.test/saml/metadata", 60),
        store.clone(),
        store,
    )
    .expect("other sp");

    let url = redirect_url(&intended, None).await;
    let fields = idp.respond(&intended, &url, "alice@example.test");

    let error = other
        .finish_login(fields)
        .await
        .expect_err("wrong audience must fail");
    assert_eq!(rejection(error), SamlRejection::AudienceMismatch);
}

#[tokio::test]
async fn replayed_response_is_rejected() {
    use acton_service::auth::saml::SamlPendingStore;

    let idp = TestIdp::new(Duration::from_secs(300));
    let store = Arc::new(InMemorySamlStore::new());
    let sp = SamlServiceProvider::from_config(
        &sp_config(&idp, SP_ENTITY_ID, 60),
        store.clone(),
        store.clone(),
    )
    .expect("sp");

    let url = redirect_url(&sp, None).await;
    let fields = idp.respond(&sp, &url, "alice@example.test");
    let request_id = {
        let xml = response_xml(&fields);
        let start = xml.find("InResponseTo=\"").unwrap() + "InResponseTo=\"".len();
        xml[start..start + xml[start..].find('"').unwrap()].to_owned()
    };

    // Capture the pending login before the first (successful) consumption so
    // the replay reaches the assertion checks rather than failing on a
    // missing request.
    let pending = store
        .take(&request_id)
        .await
        .unwrap()
        .expect("pending login exists");
    store.put(&pending, Duration::from_secs(60)).await.unwrap();

    sp.finish_login(fields.clone())
        .await
        .expect("first presentation succeeds");

    // Presenting it a second time with no pending login is refused outright.
    let error = sp
        .finish_login(fields.clone())
        .await
        .expect_err("consumed request");
    assert!(matches!(error, SamlAuthError::UnknownRequest(_)));

    // Even if the pending login were somehow reinstated, the assertion and
    // response identifiers are already in the replay store.
    store.put(&pending, Duration::from_secs(60)).await.unwrap();
    let error = sp.finish_login(fields).await.expect_err("replay must fail");
    assert_eq!(rejection(error), SamlRejection::Replayed);
}

#[tokio::test]
async fn unsolicited_response_is_rejected() {
    let idp = TestIdp::new(Duration::from_secs(300));
    let sp =
        SamlServiceProvider::from_config_in_memory(&sp_config(&idp, SP_ENTITY_ID, 60)).expect("sp");

    let error = sp
        .finish_login(vec![(
            "SAMLResponse".to_owned(),
            STANDARD.encode(b"<Response ID=\"_x\"/>"),
        )])
        .await
        .expect_err("unsolicited response must fail");
    assert_eq!(rejection(error), SamlRejection::RequestMismatch);
}

#[test]
fn metadata_with_the_wrong_entity_id_is_refused_at_startup() {
    let idp = TestIdp::new(Duration::from_secs(300));
    let mut config = sp_config(&idp, SP_ENTITY_ID, 60);
    config.idp.entity_id = "https://impostor.example.test/metadata".to_owned();
    let error =
        SamlServiceProvider::from_config_in_memory(&config).expect_err("entity id mismatch");
    assert!(error.to_string().contains("idp.metadata_path"), "{error}");
}

/// Sanity check the fixtures are what the tests assume: an RSA pair per role.
#[test]
fn fixtures_are_rsa_pems() {
    for name in ["sp.key.pem", "idp.key.pem"] {
        assert!(
            pem(name).starts_with("-----BEGIN PRIVATE KEY-----"),
            "{name}"
        );
    }
    for name in ["sp.cert.pem", "idp.cert.pem"] {
        assert!(
            pem(name).starts_with("-----BEGIN CERTIFICATE-----"),
            "{name}"
        );
    }
}
