//! OpenID Connect single sign-on: provider setup, desktop PKCE flow, ID token verification,
//! account linking, domain isolation, required mode with break-glass owners, and deactivation.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rivet_core::ErrorCode;
use rivet_core::account::{Me, RequestPasswordReset, Secret, Session, SignIn, SignInOutput, SignUp};
use rivet_core::admin::{Deactivate, ListAuditLog};
use rivet_core::member::Update;
use rivet_core::sso::{DeleteProvider, Finish, GetProvider, SetProvider, Start};
use rivet_core::workspace::{Create, Role};
use rivet_server::App;
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::sso::SsoOptions;
use rivet_server::totp::SecretKey;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::net::TcpListener;
use url::Url;
use uuid::Uuid;

use crate::harness::{PASSWORD, Person, SECRET_KEY, server_pool};

/// Loopback redirect URI used by the simulated native desktop app in tests.
const APP_REDIRECT: &str = "http://127.0.0.1:49152/callback";

/// PKCE verifier paired with its RFC 7636 `S256` challenge.
struct AppPkce {
    /// Verifier sent to `auth.sso.finish`.
    verifier: String,
    /// `S256` challenge sent to `auth.sso.start`.
    challenge: String,
}

impl AppPkce {
    /// Generates a fresh random PKCE verifier and matching `S256` challenge.
    fn new() -> Self {
        let bytes: [u8; 32] = rand::random();
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self { verifier, challenge }
    }
}

/// Generated ES256 keypair and its JWK representation for the fake OIDC provider.
struct SigningKey {
    /// Key ID advertised in JWKS and JWT headers.
    kid: String,
    /// ECDSA P-256 signing keypair.
    keypair: EcdsaKeyPair,
    /// Public JWK JSON object.
    jwk: Value,
}

impl SigningKey {
    /// Creates a fresh ECDSA P-256 key with identifier `kid`.
    fn generate(kid: &str) -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let keypair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref()).unwrap();
        let pub_bytes = keypair.public_key().as_ref();
        assert_eq!(pub_bytes.len(), 65);
        let jwk = json!({
            "kty": "EC",
            "use": "sig",
            "kid": kid,
            "alg": "ES256",
            "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]),
        });
        Self { kid: kid.to_owned(), keypair, jwk }
    }

    /// Signs `header` and `payload` into a compact JWS string.
    fn sign(&self, header: &Value, payload: &Value) -> String {
        let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap());
        let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        let input = format!("{h}.{p}");
        let sig = self.keypair.sign(&SystemRandom::new(), input.as_bytes()).unwrap();
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
    }
}

/// Controls how the fake OIDC provider crafts its next ID token.
#[derive(Clone, Debug)]
struct TokenTemplate {
    /// Subject claim (`sub`).
    sub: String,
    /// Email claim (`email`).
    email: String,
    /// `email_verified` boolean claim.
    email_verified: bool,
    /// Optional `name` claim.
    name: Option<String>,
    /// Override `iss` claim (defaults to provider issuer).
    override_iss: Option<String>,
    /// Override `aud` claim (defaults to configured `client_id`).
    override_aud: Option<Value>,
    /// Optional `azp` claim.
    azp: Option<String>,
    /// Override `nonce` claim (defaults to the nonce Rivet sent).
    override_nonce: Option<String>,
    /// `exp` offset from `clock.now()` in seconds (default `+300`).
    exp_offset_secs: i64,
    /// `iat` offset from `clock.now()` in seconds (default `0`).
    iat_offset_secs: i64,
    /// Sign using a rogue key not published in `/jwks`.
    bad_signature: bool,
    /// Emit an unsigned `alg: "none"` token instead of ES256.
    alg_none: bool,
    /// Emit a forbidden `alg: "HS256"` token instead of ES256.
    alg_hs256: bool,
}

impl TokenTemplate {
    /// Builds a valid ID token template for `sub` and `email`.
    fn valid(sub: &str, email: &str, name: &str) -> Self {
        Self {
            sub: sub.to_owned(),
            email: email.to_owned(),
            email_verified: true,
            name: Some(name.to_owned()),
            override_iss: None,
            override_aud: None,
            azp: None,
            override_nonce: None,
            exp_offset_secs: 300,
            iat_offset_secs: 0,
            bad_signature: false,
            alg_none: false,
            alg_hs256: false,
        }
    }
}

/// Recorded authorization request stored by the fake provider until `/token` exchanges its code.
struct IssuedAuthCode {
    /// Nonce sent by Rivet in the authorization URL.
    nonce: String,
    /// Server-to-provider PKCE challenge sent by Rivet.
    code_challenge: String,
    /// Client ID sent by Rivet.
    client_id: String,
    /// Token template to sign when this code is exchanged.
    template: TokenTemplate,
}

/// Shared mutable state behind the in-process fake OpenID Connect provider.
struct FakeIdpState {
    /// Provider base URL (`http://127.0.0.1:<port>`).
    base_url: String,
    /// Optional mismatched `issuer` advertised in `/.well-known/openid-configuration`.
    override_discovery_issuer: Option<String>,
    /// Expected client secret for Basic auth verification, if set.
    expected_client_secret: Option<String>,
    /// Currently published signing key.
    active_key: SigningKey,
    /// Unlisted key used to produce invalid signatures.
    rogue_key: SigningKey,
    /// Issued authorization codes awaiting `/token` exchange.
    codes: HashMap<String, IssuedAuthCode>,
    /// Clock shared with the Rivet server under test.
    clock: Clock,
}

/// Running local fake OpenID Connect provider served over loopback HTTP for integration tests.
struct FakeIdp {
    /// Bound loopback socket address.
    addr: SocketAddr,
    /// Provider issuer URL (`http://127.0.0.1:<port>`).
    issuer: String,
    /// Shared provider state for injecting keys, codes, and fault modes.
    state: Arc<Mutex<FakeIdpState>>,
    /// Number of `GET /jwks` requests served so far.
    jwks_hits: Arc<AtomicUsize>,
}

impl FakeIdp {
    /// Starts a fresh fake OIDC provider bound to an ephemeral loopback port.
    async fn start(clock: Clock, expected_client_secret: Option<&str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let state = Arc::new(Mutex::new(FakeIdpState {
            base_url: base_url.clone(),
            override_discovery_issuer: None,
            expected_client_secret: expected_client_secret.map(str::to_owned),
            active_key: SigningKey::generate("key-1"),
            rogue_key: SigningKey::generate("key-1"),
            codes: HashMap::new(),
            clock,
        }));
        let jwks_hits = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/.well-known/openid-configuration", get(idp_discovery))
            .route("/jwks", get(idp_jwks))
            .route("/token", post(idp_token))
            .with_state((Arc::clone(&state), Arc::clone(&jwks_hits)));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { addr, issuer: base_url, state, jwks_hits }
    }

    /// Replaces the provider's active signing key with a new key ID to simulate key rotation.
    fn rotate_key(&self, new_kid: &str) {
        self.state.lock().unwrap().active_key = SigningKey::generate(new_kid);
    }

    /// Simulates the user approving sign-in at the provider's authorization URL and returns the
    /// callback URL (`{redirect_uri}?code=...&state=...`) for the browser to follow back to Rivet.
    fn approve(&self, authorize_url: &str, template: TokenTemplate) -> String {
        let parsed = Url::parse(authorize_url).unwrap();
        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(params.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(params.get("code_challenge_method").map(String::as_str), Some("S256"));
        let state = params.get("state").expect("authorize URL includes state").clone();
        let nonce = params.get("nonce").expect("authorize URL includes nonce").clone();
        let code_challenge = params.get("code_challenge").expect("authorize URL includes PKCE challenge").clone();
        let client_id = params.get("client_id").expect("authorize URL includes client_id").clone();
        let redirect_uri = params.get("redirect_uri").expect("authorize URL includes redirect_uri");

        let auth_code = format!("idp_code_{}", Uuid::new_v4().simple());
        self.state.lock().unwrap().codes.insert(auth_code.clone(), IssuedAuthCode { nonce, code_challenge, client_id, template });

        let mut callback = Url::parse(redirect_uri).unwrap();
        callback.query_pairs_mut().append_pair("code", &auth_code).append_pair("state", &state);
        callback.into()
    }
}

/// Serves `GET /.well-known/openid-configuration` for [`FakeIdp`].
async fn idp_discovery(State((state, _)): State<(Arc<Mutex<FakeIdpState>>, Arc<AtomicUsize>)>) -> Json<Value> {
    let guard = state.lock().unwrap();
    let issuer = guard.override_discovery_issuer.as_deref().unwrap_or(&guard.base_url);
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{}/authorize", guard.base_url),
        "token_endpoint": format!("{}/token", guard.base_url),
        "jwks_uri": format!("{}/jwks", guard.base_url),
        "token_endpoint_auth_methods_supported": ["client_secret_basic"],
    }))
}

/// Serves `GET /jwks` for [`FakeIdp`].
async fn idp_jwks(State((state, hits)): State<(Arc<Mutex<FakeIdpState>>, Arc<AtomicUsize>)>) -> Json<Value> {
    hits.fetch_add(1, Ordering::Relaxed);
    let guard = state.lock().unwrap();
    Json(json!({ "keys": [guard.active_key.jwk.clone()] }))
}

/// Serves `POST /token` for [`FakeIdp`], checking PKCE verifier and Basic client auth before signing.
async fn idp_token(
    State((state, _)): State<(Arc<Mutex<FakeIdpState>>, Arc<AtomicUsize>)>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, Json<Value>) {
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "unsupported_grant_type" })));
    }
    let Some(code) = form.get("code") else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_request" })));
    };
    let Some(verifier) = form.get("code_verifier") else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing_code_verifier" })));
    };

    let mut guard = state.lock().unwrap();
    let Some(issued) = guard.codes.remove(code) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" })));
    };

    // Verify server-to-provider PKCE S256 challenge.
    let computed_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    if computed_challenge != issued.code_challenge {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_pkce" })));
    }

    // Verify HTTP Basic client authentication when a secret is expected.
    if let Some(expected_secret) = guard.expected_client_secret.as_deref() {
        let expected_header = format!("Basic {}", STANDARD.encode(format!("{}:{expected_secret}", issued.client_id)));
        let got = headers.get("authorization").and_then(|v| v.to_str().ok());
        if got != Some(expected_header.as_str()) {
            return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "invalid_client" })));
        }
    }

    let now = guard.clock.now().as_second();
    let tpl = issued.template;
    let iss = tpl.override_iss.unwrap_or_else(|| guard.base_url.clone());
    let aud = tpl.override_aud.unwrap_or_else(|| json!(issued.client_id));
    let nonce = tpl.override_nonce.unwrap_or(issued.nonce);

    let mut claims = json!({
        "iss": iss,
        "sub": tpl.sub,
        "aud": aud,
        "exp": now + tpl.exp_offset_secs,
        "iat": now + tpl.iat_offset_secs,
        "nonce": nonce,
        "email": tpl.email,
        "email_verified": tpl.email_verified,
    });
    if let Some(name) = tpl.name {
        claims["name"] = json!(name);
    }
    if let Some(azp) = tpl.azp {
        claims["azp"] = json!(azp);
    }

    let id_token = if tpl.alg_none {
        format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap()),
        )
    } else if tpl.alg_hs256 {
        format!(
            "{}.{}.{}",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap()),
            URL_SAFE_NO_PAD.encode(b"fake-hmac-signature-bytes"),
        )
    } else {
        let signer = if tpl.bad_signature { &guard.rogue_key } else { &guard.active_key };
        signer.sign(&json!({ "alg": "ES256", "kid": signer.kid, "typ": "JWT" }), &claims)
    };

    (StatusCode::OK, Json(json!({ "access_token": "unused", "token_type": "Bearer", "id_token": id_token })))
}

/// Starts a Rivet server configured with `public_url` set to its own bound address and `sso_options`,
/// returning both the bound `host:port` and the [`App`] handle for tests that drive sweeps directly.
async fn serve_sso_app(db: PgPool, clock: Clock, mut sso: SsoOptions) -> (String, App) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    sso.public_url = Some(format!("http://{address}"));
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        secret_key: Some(SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap()),
        clock,
        sso,
        ..AppOptions::default()
    };
    let db = server_pool(&db);
    let shutdown_db = db.clone();
    let app = App::with_options(db, Bus::local(), options);
    let app_for_serve = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_for_serve.router().into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                while !shutdown_db.is_closed() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
    });
    (address, app)
}

/// Starts a Rivet server configured with `public_url` set to its own bound address and `sso_options`.
async fn serve_sso(db: PgPool, clock: Clock, sso: SsoOptions) -> String {
    serve_sso_app(db, clock, sso).await.0
}

/// Creates a `reqwest::Client` that does not follow HTTP redirects so tests can inspect `Location`.
fn no_redirect_http() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap()
}

/// Extracts the `code` query parameter from a `303 See Other` loopback callback response.
fn extract_exchange_code(resp: &reqwest::Response) -> String {
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp.headers().get("location").unwrap().to_str().unwrap();
    let parsed = Url::parse(location).unwrap();
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert_eq!(parsed.port(), Some(49152));
    parsed.query_pairs().find(|(k, _)| k == "code").map(|(_, v)| v.into_owned()).expect("callback Location must carry ?code=")
}

/// Signs up a person with a custom email address and returns a ready [`Person`] handle.
async fn sign_up_email(address: &str, email: &str, name: &str) -> Person {
    let mut person = Person::stranger(address);
    let Session { token, .. } =
        person.call(SignUp { email: email.into(), name: name.into(), password: Secret::new(PASSWORD) }).await.unwrap();
    person.token = Some(token);
    person
}

/// Runs a full desktop SSO flow (`auth.sso.start` -> provider approval -> `/auth/sso/callback`)
/// and returns the raw callback HTTP response together with the desktop app's [`AppPkce`].
async fn run_sso_to_callback(
    address: &str,
    idp: &FakeIdp,
    email: Option<&str>,
    org_slug: Option<&str>,
    template: TokenTemplate,
) -> (reqwest::Response, AppPkce, String) {
    let pkce = AppPkce::new();
    let stranger = Person::stranger(address);
    let started = stranger
        .call(Start {
            email: email.map(str::to_owned),
            org_slug: org_slug.map(str::to_owned),
            code_challenge: pkce.challenge.clone(),
            redirect_uri: APP_REDIRECT.into(),
        })
        .await
        .unwrap();
    let callback_url = idp.approve(&started.authorize_url, template);
    let resp = no_redirect_http().get(&callback_url).send().await.unwrap();
    (resp, pkce, callback_url)
}

/// Covers provider setup, secret encryption/redaction, audit logging, happy-path JIT provisioning,
/// default workspace join, linking an existing account, `(issuer, sub)` identity stability,
/// org-slug login, non-enumeration on `auth.sso.start`, and rate-limited JWKS key rotation.
#[sqlx::test]
async fn sso_happy_path_config_provisioning_linking_and_key_rotation(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), Some("super-secret-client-pw")).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        jwks_refetch_min_interval: Duration::from_secs(60),
        ..SsoOptions::default()
    };
    let address = serve_sso(db.clone(), clock.clone(), sso).await;

    let mut founder = sign_up_email(&address, "founder@acme.com", "Founder").await;
    let ws = founder.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let org_id = ws.workspace.org_id;
    let ws_id = ws.workspace.id;
    founder.workspace = Some(ws);

    // A non-admin outsider cannot read or configure another organisation's SSO.
    let outsider = sign_up_email(&address, "outsider@other.com", "Outsider").await;
    assert_eq!(outsider.refused(GetProvider { org_id }).await, ErrorCode::Forbidden);

    // Configure OIDC provider with encrypted client secret, auto-provisioning, and default workspace.
    let provider = founder
        .call(SetProvider {
            org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "rivet-desktop".into(),
            client_secret: Update::Set(Secret::new("super-secret-client-pw")),
            domains: vec!["Acme.COM".into()],
            auto_provision: true,
            default_workspace_id: Some(ws_id),
            required: false,
        })
        .await
        .unwrap();
    assert!(provider.has_client_secret);
    assert_eq!(provider.org_slug, "acme");
    assert_eq!(provider.domains, vec!["acme.com"]);
    assert_eq!(provider.callback_url.as_deref(), Some(format!("http://{address}/auth/sso/callback").as_str()));

    // Client secret is encrypted in Postgres and never returned by `sso.getProvider` or audit logs.
    let stored_secret: Vec<u8> =
        sqlx::query_scalar("select client_secret from sso_providers where org_id = $1").bind(org_id).fetch_one(&db).await.unwrap();
    assert!(!stored_secret.windows(b"super-secret".len()).any(|w| w == b"super-secret"));
    let fetched = founder.call(GetProvider { org_id }).await.unwrap();
    assert!(fetched.provider.as_ref().unwrap().has_client_secret);
    assert_eq!(fetched.verified_domains, vec!["acme.com"]);

    let audit = founder.call(ListAuditLog::default()).await.unwrap();
    let sso_entry = audit.entries.iter().find(|e| e.action == "sso.provider_configured").expect("audit log records SSO setup");
    assert!(!sso_entry.details.to_string().contains("super-secret-client-pw"));

    // `auth.sso.start` answers the same shape for nonexistent emails in the covered domain (no enumeration).
    let stranger = Person::stranger(&address);
    let pkce_probe = AppPkce::new();
    let probe_start = stranger
        .call(Start {
            email: Some("does-not-exist@acme.com".into()),
            org_slug: None,
            code_challenge: pkce_probe.challenge,
            redirect_uri: APP_REDIRECT.into(),
        })
        .await
        .unwrap();
    assert!(probe_start.authorize_url.starts_with(&idp.issuer));

    // Happy path 1: brand-new employee is provisioned automatically and joins the default workspace.
    let (resp, pkce, _) =
        run_sso_to_callback(&address, &idp, Some("alice@acme.com"), None, TokenTemplate::valid("sub-alice", "alice@acme.com", "Alice"))
            .await;
    let code = extract_exchange_code(&resp);
    let html = resp.text().await.unwrap();
    assert!(html.contains("return to Rivet"), "callback page should tell user to return to Rivet: {html}");

    let session = stranger.call(Finish { code: Secret::new(&code), code_verifier: Secret::new(&pkce.verifier) }).await.unwrap();
    assert_eq!(session.account.email, "alice@acme.com");
    assert!(session.account.email_verified);
    let mut alice = Person::stranger(&address);
    alice.token = Some(session.token);
    let me = alice.call(Me {}).await.unwrap();
    assert_eq!(me.workspaces.len(), 1);
    assert_eq!(me.workspaces[0].workspace.id, ws_id);

    // Subsequent sign-in via org_slug matches by `(issuer, sub)` even if the IdP sends a different email.
    let (resp2, pkce2, _) =
        run_sso_to_callback(&address, &idp, None, Some("acme"), TokenTemplate::valid("sub-alice", "alice-renamed@other.invalid", "Alice"))
            .await;
    let code2 = extract_exchange_code(&resp2);
    let session2 = stranger.call(Finish { code: Secret::new(&code2), code_verifier: Secret::new(&pkce2.verifier) }).await.unwrap();
    assert_eq!(session2.account.id, session.account.id);

    // Happy path 2: existing password account links safely when email is verified on the org's domain.
    let bob_existing = sign_up_email(&address, "bob@acme.com", "Bob").await;
    let bob_id = bob_existing.call(Me {}).await.unwrap().account.id;
    let (resp_bob, pkce_bob, _) =
        run_sso_to_callback(&address, &idp, Some("bob@acme.com"), None, TokenTemplate::valid("sub-bob", "bob@acme.com", "Bob")).await;
    let code_bob = extract_exchange_code(&resp_bob);
    let bob_sso = stranger.call(Finish { code: Secret::new(&code_bob), code_verifier: Secret::new(&pkce_bob.verifier) }).await.unwrap();
    assert_eq!(bob_sso.account.id, bob_id);

    // Key rotation: rotating the key inside the refetch throttle window fails; advancing past it refetches and succeeds.
    idp.rotate_key("key-2");
    let hits_before = idp.jwks_hits.load(Ordering::Relaxed);
    let (resp_throttled, _, _) =
        run_sso_to_callback(&address, &idp, Some("alice@acme.com"), None, TokenTemplate::valid("sub-alice", "alice@acme.com", "Alice"))
            .await;
    assert_eq!(resp_throttled.status(), StatusCode::FORBIDDEN);
    assert_eq!(idp.jwks_hits.load(Ordering::Relaxed), hits_before, "JWKS refetch must be rate-limited");

    clock.advance(Duration::from_secs(61));
    let (resp_rotated, pkce_rotated, _) =
        run_sso_to_callback(&address, &idp, Some("alice@acme.com"), None, TokenTemplate::valid("sub-alice", "alice@acme.com", "Alice"))
            .await;
    let code_rotated = extract_exchange_code(&resp_rotated);
    assert_eq!(idp.jwks_hits.load(Ordering::Relaxed), hits_before + 1);
    let rotated_session =
        stranger.call(Finish { code: Secret::new(&code_rotated), code_verifier: Secret::new(&pkce_rotated.verifier) }).await.unwrap();
    assert_eq!(rotated_session.account.id, session.account.id);

    // Deleting the provider removes it cleanly and writes an audit entry.
    founder.call(DeleteProvider { org_id }).await.unwrap();
    assert!(founder.call(GetProvider { org_id }).await.unwrap().provider.is_none());
}

/// Covers every ID token validation failure: wrong nonce, wrong audience, wrong issuer, wrong
/// signature, expired token, `alg: none`, `HS256`, and discovery issuer mismatch.
#[sqlx::test]
async fn sso_rejects_bad_tokens_and_discovery_mismatch(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        ..SsoOptions::default()
    };
    let address = serve_sso(db, clock.clone(), sso).await;

    let founder = sign_up_email(&address, "founder@acme.com", "Founder").await;
    let ws = founder.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let org_id = ws.workspace.org_id;
    founder
        .call(SetProvider {
            org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "rivet-desktop".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();

    let mut wrong_nonce = TokenTemplate::valid("u1", "u1@acme.com", "U1");
    wrong_nonce.override_nonce = Some("wrong-nonce".into());

    let mut wrong_aud = TokenTemplate::valid("u1", "u1@acme.com", "U1");
    wrong_aud.override_aud = Some(json!("some-other-client"));

    let mut multi_aud_no_azp = TokenTemplate::valid("u1", "u1@acme.com", "U1");
    multi_aud_no_azp.override_aud = Some(json!(["rivet-desktop", "extra-aud"]));

    let mut wrong_iss = TokenTemplate::valid("u1", "u1@acme.com", "U1");
    wrong_iss.override_iss = Some("https://evil.example.com".into());

    let mut bad_sig = TokenTemplate::valid("u1", "u1@acme.com", "U1");
    bad_sig.bad_signature = true;

    let mut expired = TokenTemplate::valid("u1", "u1@acme.com", "U1");
    expired.exp_offset_secs = -120;

    let mut alg_none = TokenTemplate::valid("u1", "u1@acme.com", "U1");
    alg_none.alg_none = true;

    let mut alg_hs256 = TokenTemplate::valid("u1", "u1@acme.com", "U1");
    alg_hs256.alg_hs256 = true;

    for (label, tpl) in [
        ("wrong_nonce", wrong_nonce),
        ("wrong_aud", wrong_aud),
        ("multi_aud_no_azp", multi_aud_no_azp),
        ("wrong_iss", wrong_iss),
        ("bad_sig", bad_sig),
        ("expired", expired),
        ("alg_none", alg_none),
        ("alg_hs256", alg_hs256),
    ] {
        let (resp, _, _) = run_sso_to_callback(&address, &idp, Some("u1@acme.com"), None, tpl).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{label} must be refused");
    }

    // Discovery issuer mismatch is rejected before authorization even starts.
    idp.state.lock().unwrap().override_discovery_issuer = Some("https://impostor.example.com".into());
    // Advance clock past the 1-hour discovery cache TTL so `auth.sso.start` re-fetches discovery.
    clock.advance(Duration::from_secs(3601));
    let stranger = Person::stranger(&address);
    assert_eq!(
        stranger
            .refused(Start {
                email: Some("u1@acme.com".into()),
                org_slug: None,
                code_challenge: AppPkce::new().challenge,
                redirect_uri: APP_REDIRECT.into(),
            })
            .await,
        ErrorCode::Forbidden
    );
}

/// Covers single-use `state`, single-use one-time exchange code, and PKCE verifier verification.
#[sqlx::test]
async fn sso_refuses_reused_state_reused_code_and_wrong_pkce_verifier(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        ..SsoOptions::default()
    };
    let address = serve_sso(db, clock, sso).await;

    let founder = sign_up_email(&address, "founder@acme.com", "Founder").await;
    let ws = founder.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    founder
        .call(SetProvider {
            org_id: ws.workspace.org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "rivet-desktop".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();

    let (resp, pkce, callback_url) =
        run_sso_to_callback(&address, &idp, Some("ada@acme.com"), None, TokenTemplate::valid("sub-ada", "ada@acme.com", "Ada")).await;
    let code = extract_exchange_code(&resp);

    // Replaying the exact same callback URL (reused `state`) fails immediately.
    let replayed = no_redirect_http().get(&callback_url).send().await.unwrap();
    assert_eq!(replayed.status(), StatusCode::BAD_REQUEST);

    // Wrong PKCE verifier is refused without issuing a session.
    let stranger = Person::stranger(&address);
    let wrong_pkce = AppPkce::new();
    assert_eq!(
        stranger.refused(Finish { code: Secret::new(&code), code_verifier: Secret::new(&wrong_pkce.verifier) }).await,
        ErrorCode::Unauthenticated
    );

    // Right PKCE verifier succeeds once, and reusing the one-time code fails.
    let session = stranger.call(Finish { code: Secret::new(&code), code_verifier: Secret::new(&pkce.verifier) }).await.unwrap();
    assert_eq!(session.account.email, "ada@acme.com");
    assert_eq!(
        stranger.refused(Finish { code: Secret::new(&code), code_verifier: Secret::new(&pkce.verifier) }).await,
        ErrorCode::Unauthenticated
    );
}

/// Covers unverified email refusal and cross-organisation domain takeover prevention.
#[sqlx::test]
async fn sso_refuses_unverified_email_and_another_organisations_domain(db: PgPool) {
    let clock = Clock::default();
    let idp_acme = FakeIdp::start(clock.clone(), None).await;
    let idp_evil = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into()), ("evil".into(), "evil.com".into())],
        allowed_loopback_targets: vec![idp_acme.addr, idp_evil.addr],
        ..SsoOptions::default()
    };
    let address = serve_sso(db, clock, sso).await;

    let acme_founder = sign_up_email(&address, "ceo@acme.com", "Acme CEO").await;
    let acme_ws = acme_founder.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    acme_founder
        .call(SetProvider {
            org_id: acme_ws.workspace.org_id,
            issuer_url: idp_acme.issuer.clone(),
            client_id: "acme-client".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: Some(acme_ws.workspace.id),
            required: false,
        })
        .await
        .unwrap();

    let evil_admin = sign_up_email(&address, "admin@evil.com", "Evil Admin").await;
    let evil_ws = evil_admin.call(Create { name: "Evil".into(), org_id: None }).await.unwrap();

    // Evil org admin cannot claim `acme.com` on their provider.
    assert_eq!(
        evil_admin
            .refused(SetProvider {
                org_id: evil_ws.workspace.org_id,
                issuer_url: idp_evil.issuer.clone(),
                client_id: "evil-client".into(),
                client_secret: Update::Keep,
                domains: vec!["acme.com".into()],
                auto_provision: true,
                default_workspace_id: None,
                required: false,
            })
            .await,
        ErrorCode::Forbidden
    );

    // Evil org configures its own verified domain `evil.com`, then tries to assert `ceo@acme.com`.
    evil_admin
        .call(SetProvider {
            org_id: evil_ws.workspace.org_id,
            issuer_url: idp_evil.issuer.clone(),
            client_id: "evil-client".into(),
            client_secret: Update::Keep,
            domains: vec!["evil.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();

    let (takeover_resp, _, _) =
        run_sso_to_callback(&address, &idp_evil, None, Some("evil"), TokenTemplate::valid("evil-sub", "ceo@acme.com", "Fake CEO")).await;
    assert_eq!(takeover_resp.status(), StatusCode::FORBIDDEN);

    // Unverified email (`email_verified: false`) is refused even from Acme's own provider.
    let mut unverified = TokenTemplate::valid("sub-ceo", "ceo@acme.com", "Acme CEO");
    unverified.email_verified = false;
    let (unverified_resp, _, _) = run_sso_to_callback(&address, &idp_acme, Some("ceo@acme.com"), None, unverified).await;
    assert_eq!(unverified_resp.status(), StatusCode::FORBIDDEN);
}

/// Someone who signed up with another person's address, and never confirmed it, loses access when
/// the real person signs in through their company.
#[sqlx::test]
async fn sso_ends_access_of_whoever_took_the_address_first(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        ..SsoOptions::default()
    };
    let address = serve_sso(db, clock, sso).await;

    let founder = sign_up_email(&address, "ceo@acme.com", "Acme CEO").await;
    let ws = founder.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    founder
        .call(SetProvider {
            org_id: ws.workspace.org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "acme-client".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: false,
            default_workspace_id: Some(ws.workspace.id),
            required: false,
        })
        .await
        .unwrap();

    let stranger = sign_up_email(&address, "ada@acme.com", "Not Ada").await;
    let template = TokenTemplate::valid("sub-ada", "ada@acme.com", "Ada Lovelace");
    let (resp, pkce, _) = run_sso_to_callback(&address, &idp, Some("ada@acme.com"), None, template).await;
    let code = Secret::new(extract_exchange_code(&resp));
    let mut ada = Person::stranger(&address);
    let session = ada.call(Finish { code, code_verifier: Secret::new(pkce.verifier.clone()) }).await.unwrap();
    ada.token = Some(session.token);
    ada.call(Me {}).await.unwrap();

    // The stranger's session and password no longer work.
    assert_eq!(stranger.refused(Me {}).await, ErrorCode::Unauthenticated);
    let sign_in = SignIn { email: "ada@acme.com".into(), password: Secret::new(PASSWORD) };
    assert_eq!(Person::stranger(&address).refused(sign_in).await, ErrorCode::Unauthenticated);

    // The organisation's owner links too, and keeps the password that gets them in without the provider.
    let template = TokenTemplate::valid("sub-ceo", "ceo@acme.com", "Acme CEO");
    let (resp, _, _) = run_sso_to_callback(&address, &idp, Some("ceo@acme.com"), None, template).await;
    extract_exchange_code(&resp);
    founder.call(Me {}).await.unwrap();
}

/// Covers `required` mode (refusing password sign-in, sign-up, and reset; ending existing password
/// sessions while keeping SSO sessions alive) and break-glass access for the organisation owner.
#[sqlx::test]
async fn sso_required_mode_ends_password_sessions_and_keeps_break_glass_owner(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        ..SsoOptions::default()
    };
    let address = serve_sso(db, clock, sso).await;

    let mut owner = sign_up_email(&address, "owner@acme.com", "Owner").await;
    let ws = owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let org_id = ws.workspace.org_id;
    let ws_id = ws.workspace.id;
    owner.workspace = Some(ws);

    // Employee signs up with a password before SSO is required, and also gets an SSO session.
    let employee_pw = sign_up_email(&address, "emp@acme.com", "Employee").await;
    owner
        .call(SetProvider {
            org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "rivet-desktop".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: Some(ws_id),
            required: false,
        })
        .await
        .unwrap();

    let (resp, pkce, _) =
        run_sso_to_callback(&address, &idp, Some("emp@acme.com"), None, TokenTemplate::valid("sub-emp", "emp@acme.com", "Employee")).await;
    let code = extract_exchange_code(&resp);
    let stranger = Person::stranger(&address);
    let sso_session = stranger.call(Finish { code: Secret::new(&code), code_verifier: Secret::new(&pkce.verifier) }).await.unwrap();
    let mut employee_sso = Person::stranger(&address);
    employee_sso.token = Some(sso_session.token);

    // Turn on `required: true`.
    owner
        .call(SetProvider {
            org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "rivet-desktop".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: Some(ws_id),
            required: true,
        })
        .await
        .unwrap();

    // Employee's existing password session ended, while their SSO session and the owner's session stay live.
    assert_eq!(employee_pw.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert_eq!(employee_sso.call(Me {}).await.unwrap().account.email, "emp@acme.com");
    assert_eq!(owner.call(Me {}).await.unwrap().account.email, "owner@acme.com");

    // Password sign-in, sign-up, and password reset are refused for covered accounts (and nonexistent ones identically).
    let emp_err = stranger.call(SignIn { email: "emp@acme.com".into(), password: Secret::new(PASSWORD) }).await.unwrap_err();
    let ghost_err = stranger.call(SignIn { email: "ghost@acme.com".into(), password: Secret::new(PASSWORD) }).await.unwrap_err();
    assert_eq!(emp_err.code, ErrorCode::Forbidden);
    assert_eq!(emp_err, ghost_err);
    assert!(emp_err.message.contains("single sign-on"), "{}", emp_err.message);

    let reset_err = stranger.call(RequestPasswordReset { email: "emp@acme.com".into() }).await.unwrap_err();
    assert_eq!(reset_err.code, ErrorCode::Forbidden);
    assert!(reset_err.message.contains("single sign-on"), "{}", reset_err.message);

    assert_eq!(
        stranger.refused(SignUp { email: "newbie@acme.com".into(), name: "Newbie".into(), password: Secret::new(PASSWORD) }).await,
        ErrorCode::Forbidden
    );

    // Break-glass: the organisation owner can still sign in with their password even when SSO is required.
    let SignInOutput::SignedIn { session: owner_relogin } =
        stranger.call(SignIn { email: "owner@acme.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected break-glass owner sign-in to succeed");
    };
    assert_eq!(owner_relogin.account.email, "owner@acme.com");
}

/// Covers refusing SSO sign-in for a member deactivated by an admin in the organisation's workspace.
#[sqlx::test]
async fn sso_refuses_deactivated_member(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        ..SsoOptions::default()
    };
    let address = serve_sso(db, clock, sso).await;

    let mut owner = sign_up_email(&address, "owner@acme.com", "Owner").await;
    let ws = owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let org_id = ws.workspace.org_id;
    let ws_id = ws.workspace.id;
    owner.workspace = Some(ws);

    owner
        .call(SetProvider {
            org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "rivet-desktop".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: Some(ws_id),
            required: false,
        })
        .await
        .unwrap();

    // Carol signs in via SSO and auto-joins Acme's workspace.
    let (resp, pkce, _) =
        run_sso_to_callback(&address, &idp, Some("carol@acme.com"), None, TokenTemplate::valid("sub-carol", "carol@acme.com", "Carol"))
            .await;
    let code = extract_exchange_code(&resp);
    let stranger = Person::stranger(&address);
    let carol_session = stranger.call(Finish { code: Secret::new(&code), code_verifier: Secret::new(&pkce.verifier) }).await.unwrap();
    let mut carol = Person::stranger(&address);
    carol.token = Some(carol_session.token);
    let carol_member_id = carol.call(Me {}).await.unwrap().workspaces[0].member_id;

    // Owner deactivates Carol.
    owner.call(Deactivate { member: carol_member_id }).await.unwrap();
    assert_eq!(owner.boot().await.members.iter().find(|m| m.id == carol_member_id).unwrap().role, Role::Member);

    // Carol can no longer sign in through Acme's SSO provider or silently rejoin the workspace.
    let (deactivated_resp, _, _) =
        run_sso_to_callback(&address, &idp, Some("carol@acme.com"), None, TokenTemplate::valid("sub-carol", "carol@acme.com", "Carol"))
            .await;
    assert_eq!(deactivated_resp.status(), StatusCode::FORBIDDEN);
}

/// Confirms concurrent password sign-ins and sign-ups racing with `sso.setProvider(required = true)`
/// never leave a surviving password session for any covered non-owner account.
#[sqlx::test]
async fn sso_required_mode_concurrent_password_sign_ins_leave_no_password_sessions(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        ..SsoOptions::default()
    };
    let address = serve_sso(db.clone(), clock, sso).await;

    let mut owner = sign_up_email(&address, "owner@acme.com", "Owner").await;
    let owner_id = owner.call(Me {}).await.unwrap().account.id;
    let ws = owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let org_id = ws.workspace.org_id;
    owner.workspace = Some(ws);

    let _emp1 = sign_up_email(&address, "emp1@acme.com", "Emp One").await;
    let _emp2 = sign_up_email(&address, "emp2@acme.com", "Emp Two").await;

    for round in 0..3 {
        owner
            .call(SetProvider {
                org_id,
                issuer_url: idp.issuer.clone(),
                client_id: "rivet-desktop".into(),
                client_secret: Update::Keep,
                domains: vec!["acme.com".into()],
                auto_provision: true,
                default_workspace_id: None,
                required: false,
            })
            .await
            .unwrap();

        let s1 = Person::stranger(&address);
        let s2 = Person::stranger(&address);
        let s3 = Person::stranger(&address);
        let newbie_email = format!("newbie{round}@acme.com");

        let (set_res, sign_in_1, sign_in_2, sign_up_3) = tokio::join!(
            owner.call(SetProvider {
                org_id,
                issuer_url: idp.issuer.clone(),
                client_id: "rivet-desktop".into(),
                client_secret: Update::Keep,
                domains: vec!["acme.com".into()],
                auto_provision: true,
                default_workspace_id: None,
                required: true,
            }),
            s1.call(SignIn { email: "emp1@acme.com".into(), password: Secret::new(PASSWORD) }),
            s2.call(SignIn { email: "emp2@acme.com".into(), password: Secret::new(PASSWORD) }),
            s3.call(SignUp { email: newbie_email, name: "Newbie".into(), password: Secret::new(PASSWORD) }),
        );
        set_res.unwrap();

        // Any racing password login/sign-up either failed with `Forbidden` or had its session
        // deleted before `set_provider` committed.
        for outcome in [sign_in_1, sign_in_2] {
            match outcome {
                Ok(SignInOutput::SignedIn { session }) => {
                    let mut p = Person::stranger(&address);
                    p.token = Some(session.token);
                    assert_eq!(p.refused(Me {}).await, ErrorCode::Unauthenticated);
                }
                Ok(SignInOutput::TwoFactor { .. }) => panic!("unexpected 2FA challenge"),
                Err(err) => assert_eq!(err.code, ErrorCode::Forbidden),
            }
        }
        match sign_up_3 {
            Ok(session) => {
                let mut p = Person::stranger(&address);
                p.token = Some(session.token);
                assert_eq!(p.refused(Me {}).await, ErrorCode::Unauthenticated);
            }
            Err(err) => assert_eq!(err.code, ErrorCode::Forbidden),
        }

        let surviving: i64 = sqlx::query_scalar(
            "select count(*)
               from sessions s
               join accounts a on a.id = s.account_id
              where lower(split_part(a.email::text, '@', 2)) = 'acme.com'
                and s.auth_method = 'password'
                and a.id <> $1",
        )
        .bind(owner_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(surviving, 0, "no covered non-owner password sessions may survive round {round}");
    }

    // Break-glass owner session stayed alive throughout.
    assert_eq!(owner.call(Me {}).await.unwrap().account.id, owner_id);
}

/// Covers sharing one OIDC issuer across organisations: allowed when a domain moves to a second
/// organisation on the same issuer, refused for the organisation that lost the domain, and refused
/// when another organisation names the same issuer without owning the account's domain.
#[sqlx::test]
async fn sso_shared_issuer_allows_domain_owner_and_blocks_other_orgs(db: PgPool) {
    let clock = Clock::default();
    let shared_idp = FakeIdp::start(clock.clone(), None).await;

    // Phase 1: Org A owns `acme.com` and `legacy.com` on the shared issuer.
    let sso_phase1 = SsoOptions {
        verified_domains: vec![("orga".into(), "acme.com".into()), ("orga".into(), "legacy.com".into())],
        allowed_loopback_targets: vec![shared_idp.addr],
        ..SsoOptions::default()
    };
    let addr1 = serve_sso(db.clone(), clock.clone(), sso_phase1).await;

    let founder_a = sign_up_email(&addr1, "admin@legacy.com", "Admin A").await;
    let ws_a = founder_a.call(Create { name: "OrgA".into(), org_id: None }).await.unwrap();
    let org_a = ws_a.workspace.org_id;
    founder_a
        .call(SetProvider {
            org_id: org_a,
            issuer_url: shared_idp.issuer.clone(),
            client_id: "client-a".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into(), "legacy.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();

    // Alice signs in via Org A, linking `(P_A, shared_issuer, sub-alice) -> alice`.
    let (resp1, pkce1, _) = run_sso_to_callback(
        &addr1,
        &shared_idp,
        Some("alice@acme.com"),
        None,
        TokenTemplate::valid("sub-alice", "alice@acme.com", "Alice"),
    )
    .await;
    let code1 = extract_exchange_code(&resp1);
    let alice_session_1 =
        Person::stranger(&addr1).call(Finish { code: Secret::new(&code1), code_verifier: Secret::new(&pkce1.verifier) }).await.unwrap();

    // Org A drops `acme.com` (keeping `legacy.com`), while its old `sso_identities` row for Alice remains.
    founder_a
        .call(SetProvider {
            org_id: org_a,
            issuer_url: shared_idp.issuer.clone(),
            client_id: "client-a".into(),
            client_secret: Update::Keep,
            domains: vec!["legacy.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();

    // Phase 2: Operator assigns `acme.com` to Org B and `evil.com` to Org Evil; all three use `shared_idp`.
    let sso_phase2 = SsoOptions {
        verified_domains: vec![
            ("orga".into(), "legacy.com".into()),
            ("orgb".into(), "acme.com".into()),
            ("evil".into(), "evil.com".into()),
        ],
        allowed_loopback_targets: vec![shared_idp.addr],
        ..SsoOptions::default()
    };
    let addr2 = serve_sso(db, clock, sso_phase2).await;

    let founder_b = sign_up_email(&addr2, "admin@orgb-setup.example", "Admin B").await;
    let ws_b = founder_b.call(Create { name: "OrgB".into(), org_id: None }).await.unwrap();
    founder_b
        .call(SetProvider {
            org_id: ws_b.workspace.org_id,
            issuer_url: shared_idp.issuer.clone(),
            client_id: "client-b".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();

    let founder_evil = sign_up_email(&addr2, "admin@evil.com", "Admin Evil").await;
    let ws_evil = founder_evil.call(Create { name: "Evil".into(), org_id: None }).await.unwrap();
    founder_evil
        .call(SetProvider {
            org_id: ws_evil.workspace.org_id,
            issuer_url: shared_idp.issuer.clone(),
            client_id: "client-evil".into(),
            client_secret: Update::Keep,
            domains: vec!["evil.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();

    // Allowed: Alice signs in through Org B using the same `(shared_issuer, sub-alice)` identity.
    let (resp_b, pkce_b, _) =
        run_sso_to_callback(&addr2, &shared_idp, None, Some("orgb"), TokenTemplate::valid("sub-alice", "alice@acme.com", "Alice")).await;
    let code_b = extract_exchange_code(&resp_b);
    let alice_session_2 =
        Person::stranger(&addr2).call(Finish { code: Secret::new(&code_b), code_verifier: Secret::new(&pkce_b.verifier) }).await.unwrap();
    assert_eq!(alice_session_2.account.id, alice_session_1.account.id);

    // Refused: Org A no longer covers `acme.com`, even though its old `sso_identities` link exists.
    let (resp_a_stale, _, _) =
        run_sso_to_callback(&addr2, &shared_idp, None, Some("orga"), TokenTemplate::valid("sub-alice", "alice@acme.com", "Alice")).await;
    assert_eq!(resp_a_stale.status(), StatusCode::FORBIDDEN);

    // Refused: Org Evil named the same issuer but does not cover `acme.com`.
    let (resp_evil, _, _) =
        run_sso_to_callback(&addr2, &shared_idp, None, Some("evil"), TokenTemplate::valid("sub-alice", "alice@acme.com", "Alice")).await;
    assert_eq!(resp_evil.status(), StatusCode::FORBIDDEN);
}

/// Confirms `sso::sweep_once` deletes expired abandoned and completed flows and exchange codes
/// while leaving unexpired rows intact.
#[sqlx::test]
async fn sso_sweep_removes_expired_flows_and_codes_and_keeps_live_ones(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        flow_ttl: Duration::from_secs(60),
        exchange_code_ttl: Duration::from_secs(60),
        ..SsoOptions::default()
    };
    let (address, app) = serve_sso_app(db.clone(), clock.clone(), sso).await;

    let owner = sign_up_email(&address, "owner@acme.com", "Owner").await;
    let ws = owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    owner
        .call(SetProvider {
            org_id: ws.workspace.org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "rivet-desktop".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();

    let stranger = Person::stranger(&address);
    // 1. Abandoned flow (expires at t + 60).
    stranger
        .call(Start {
            email: Some("a@acme.com".into()),
            org_slug: None,
            code_challenge: AppPkce::new().challenge,
            redirect_uri: APP_REDIRECT.into(),
        })
        .await
        .unwrap();
    // 2. Consumed flow + unused exchange code (both expire at t + 60).
    let (resp_unused, _, _) =
        run_sso_to_callback(&address, &idp, Some("b@acme.com"), None, TokenTemplate::valid("sub-b", "b@acme.com", "B")).await;
    let _unused_code = extract_exchange_code(&resp_unused);
    // 3. Consumed flow + used exchange code (both expire at t + 60).
    let (resp_used, pkce_used, _) =
        run_sso_to_callback(&address, &idp, Some("c@acme.com"), None, TokenTemplate::valid("sub-c", "c@acme.com", "C")).await;
    let used_code = extract_exchange_code(&resp_used);
    stranger.call(Finish { code: Secret::new(&used_code), code_verifier: Secret::new(&pkce_used.verifier) }).await.unwrap();

    // Advance 30s and create live rows that expire at t + 90.
    clock.advance(Duration::from_secs(30));
    stranger
        .call(Start {
            email: Some("live@acme.com".into()),
            org_slug: None,
            code_challenge: AppPkce::new().challenge,
            redirect_uri: APP_REDIRECT.into(),
        })
        .await
        .unwrap();
    let (resp_live, _, _) =
        run_sso_to_callback(&address, &idp, Some("live2@acme.com"), None, TokenTemplate::valid("sub-l", "live2@acme.com", "Live")).await;
    let _live_code = extract_exchange_code(&resp_live);

    // Advance 31s (t = 61s): first 3 flows and first 2 codes expired; newer rows still live.
    clock.advance(Duration::from_secs(31));
    let report = rivet_server::sso::sweep_once(&app).await.unwrap();
    assert_eq!(report.expired_flows, 3);
    assert_eq!(report.expired_codes, 2);

    let remaining_flows: i64 = sqlx::query_scalar("select count(*) from sso_flows").fetch_one(&db).await.unwrap();
    let remaining_codes: i64 = sqlx::query_scalar("select count(*) from sso_exchange_codes").fetch_one(&db).await.unwrap();
    assert_eq!(remaining_flows, 2);
    assert_eq!(remaining_codes, 1);

    // Advance past t + 90s: everything clears out.
    clock.advance(Duration::from_secs(30));
    let report2 = rivet_server::sso::sweep_once(&app).await.unwrap();
    assert_eq!(report2.expired_flows, 2);
    assert_eq!(report2.expired_codes, 1);
}

/// Confirms SSO provider configuration and deletion write consistent audit entries across every
/// workspace in the organisation where the acting admin is a member.
#[sqlx::test]
async fn sso_admin_changes_write_audit_logs_across_org_workspaces(db: PgPool) {
    let clock = Clock::default();
    let idp = FakeIdp::start(clock.clone(), None).await;
    let sso = SsoOptions {
        verified_domains: vec![("acme".into(), "acme.com".into())],
        allowed_loopback_targets: vec![idp.addr],
        ..SsoOptions::default()
    };
    let address = serve_sso(db, clock, sso).await;

    let mut owner_ws1 = sign_up_email(&address, "owner@acme.com", "Owner").await;
    let ws1 = owner_ws1.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let org_id = ws1.workspace.org_id;
    let ws2 = owner_ws1.call(Create { name: "Acme Labs".into(), org_id: Some(org_id) }).await.unwrap();
    let mut owner_ws2 = owner_ws1.clone();
    owner_ws1.workspace = Some(ws1);
    owner_ws2.workspace = Some(ws2);

    let provider = owner_ws1
        .call(SetProvider {
            org_id,
            issuer_url: idp.issuer.clone(),
            client_id: "rivet-desktop".into(),
            client_secret: Update::Keep,
            domains: vec!["acme.com".into()],
            auto_provision: true,
            default_workspace_id: None,
            required: false,
        })
        .await
        .unwrap();
    owner_ws1.call(DeleteProvider { org_id }).await.unwrap();

    for ws_caller in [&owner_ws1, &owner_ws2] {
        let audit = ws_caller.call(ListAuditLog::default()).await.unwrap();
        assert!(audit.entries.iter().any(|e| e.action == "sso.provider_configured" && e.target_id == Some(provider.id.0)));
        assert!(audit.entries.iter().any(|e| e.action == "sso.provider_deleted" && e.target_id == Some(provider.id.0)));
    }
}
