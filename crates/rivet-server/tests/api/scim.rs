//! SCIM 2.0 provisioning: bearer tokens, discovery, user lifecycle, profile edit preservation,
//! account takeover protection, deactivation and reactivation across workspaces, groups, filters,
//! pagination, Okta/Entra payload compatibility, limits, and cross-organisation isolation.

use std::time::Duration;

use reqwest::StatusCode;
use rivet_core::account::{Me, Secret, Session, SignIn, SignUp, VerifyEmail};
use rivet_core::admin::ListAuditLog;
use rivet_core::group::{Create as CreateGroup, List as ListGroups, Members as GroupMembers};
use rivet_core::member::{Update, UpdateProfile};
use rivet_core::scim::{CreateToken, ListTokens, RevokeToken};
use rivet_core::sso::SetProvider;
use rivet_core::workspace::{AcceptInvite, Create, CreateInvite, Role};
use rivet_core::{AccountId, ErrorCode, GroupId, OrgId, WorkspaceId};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::limits::{LimitRules, Rule};
use rivet_server::mail::Mailer;
use rivet_server::scim::{MAX_SCIM_BODY, MAX_SCIM_GROUP_MEMBERS};
use rivet_server::sso::SsoOptions;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::time::timeout;
use uuid::Uuid;

use crate::harness::{MailBox, PASSWORD, PATIENCE, Person, extract_code, serve_with};

/// Starts a server with operator-verified domains and optional custom clock, rate limits, and mailer.
async fn serve_scim_with_mailer(
    db: PgPool,
    verified_domains: Vec<(String, String)>,
    clock: Clock,
    limits: LimitRules,
    mailer: Mailer,
) -> String {
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        limits,
        mailer,
        clock,
        sso: SsoOptions {
            public_url: Some("https://chat.acme.test".into()),
            verified_domains,
            allow_private_ips: true,
            ..SsoOptions::default()
        },
        ..AppOptions::default()
    };
    serve_with(db, Bus::local(), options).await
}

/// Starts a server with operator-verified domains and optional custom clock and rate limits.
async fn serve_scim(db: PgPool, verified_domains: Vec<(String, String)>, clock: Clock, limits: LimitRules) -> String {
    serve_scim_with_mailer(db, verified_domains, clock, limits, Mailer::discard()).await
}

/// Configures an organisation's SSO provider with `default_workspace_id` and creates one SCIM token.
async fn setup_org_scim(admin: &Person, domain: &str, token_name: &str) -> (OrgId, WorkspaceId, Secret) {
    let ws = admin.workspace.as_ref().unwrap().workspace.clone();
    let org_id = ws.org_id;
    admin
        .call(SetProvider {
            org_id,
            issuer_url: format!("https://idp.{domain}"),
            client_id: "rivet-scim-test".into(),
            client_secret: Update::Keep,
            domains: vec![domain.into()],
            auto_provision: true,
            default_workspace_id: Some(ws.id),
            required: false,
        })
        .await
        .unwrap();
    let created = admin.call(CreateToken { org_id, name: token_name.into(), expires_at: None }).await.unwrap();
    (org_id, ws.id, created.token)
}

/// Helper client for talking to `/scim/v2/*` with a bearer token.
struct ScimClient {
    /// Reused HTTP client.
    http: reqwest::Client,
    /// Server `host:port`.
    address: String,
    /// Optional raw bearer token.
    token: Option<Secret>,
}

impl ScimClient {
    /// Creates an authenticated SCIM client.
    fn new(address: &str, token: Secret) -> Self {
        Self { http: reqwest::Client::new(), address: address.into(), token: Some(token) }
    }

    /// Creates an unauthenticated SCIM client.
    fn anonymous(address: &str) -> Self {
        Self { http: reqwest::Client::new(), address: address.into(), token: None }
    }

    /// Sends a `GET` request to `/scim/v2{path}`.
    async fn get(&self, path: &str) -> reqwest::Response {
        let mut req = self.http.get(format!("http://{}/scim/v2{path}", self.address));
        if let Some(token) = &self.token {
            req = req.bearer_auth(token.expose());
        }
        req.send().await.unwrap()
    }

    /// Sends a `POST` request to `/scim/v2{path}` with `application/scim+json`.
    async fn post(&self, path: &str, body: &Value) -> reqwest::Response {
        let mut req = self
            .http
            .post(format!("http://{}/scim/v2{path}", self.address))
            .header("content-type", "application/scim+json")
            .body(serde_json::to_vec(body).unwrap());
        if let Some(token) = &self.token {
            req = req.bearer_auth(token.expose());
        }
        req.send().await.unwrap()
    }

    /// Sends a `PUT` request to `/scim/v2{path}` with `application/scim+json`.
    async fn put(&self, path: &str, body: &Value) -> reqwest::Response {
        let mut req = self
            .http
            .put(format!("http://{}/scim/v2{path}", self.address))
            .header("content-type", "application/scim+json")
            .body(serde_json::to_vec(body).unwrap());
        if let Some(token) = &self.token {
            req = req.bearer_auth(token.expose());
        }
        req.send().await.unwrap()
    }

    /// Sends a `PATCH` request to `/scim/v2{path}` with `application/scim+json`.
    async fn patch(&self, path: &str, body: &Value) -> reqwest::Response {
        let mut req = self
            .http
            .patch(format!("http://{}/scim/v2{path}", self.address))
            .header("content-type", "application/scim+json")
            .body(serde_json::to_vec(body).unwrap());
        if let Some(token) = &self.token {
            req = req.bearer_auth(token.expose());
        }
        req.send().await.unwrap()
    }

    /// Sends a `DELETE` request to `/scim/v2{path}`.
    async fn delete(&self, path: &str) -> reqwest::Response {
        let mut req = self.http.delete(format!("http://{}/scim/v2{path}", self.address));
        if let Some(token) = &self.token {
            req = req.bearer_auth(token.expose());
        }
        req.send().await.unwrap()
    }
}

/// Asserts that `response` has the expected status, `application/scim+json` content type, and parses as JSON.
async fn assert_scim_json(response: reqwest::Response, expected: StatusCode) -> Value {
    let status = response.status();
    let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    let text = response.text().await.unwrap();
    assert_eq!(status, expected, "unexpected status with body: {text}");
    assert_eq!(content_type, "application/scim+json", "expected SCIM content type");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid JSON ({e}): {text}"))
}

/// Signs up a person with an explicit email address.
async fn sign_up_email(address: &str, email: &str, name: &str) -> Person {
    let mut person = Person::stranger(address);
    let Session { token, .. } =
        person.call(SignUp { email: email.into(), name: name.into(), password: Secret::new(PASSWORD) }).await.unwrap();
    person.token = Some(token);
    person
}

/// Token management, discovery endpoints, expiry, revocation, cheap `last_used_at`, audit entries,
/// and strict authentication enforcement (no token, wrong token type, revoked, expired).
#[sqlx::test]
async fn tokens_discovery_and_auth_enforcement(db: PgPool) {
    let clock = Clock::default();
    let addr = serve_scim(db, vec![("acme".into(), "acme.com".into())], clock.clone(), LimitRules::default()).await;

    let mut owner = sign_up_email(&addr, "owner@acme.com", "Owner").await;
    owner.workspace = Some(owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap());
    let org_id = owner.workspace.as_ref().unwrap().workspace.org_id;
    let member = owner.invite("Regular", Role::Member).await;

    // Non-admins cannot create, list, or revoke SCIM tokens.
    assert_eq!(member.refused(CreateToken { org_id, name: "Nope".into(), expires_at: None }).await, ErrorCode::Forbidden);
    assert_eq!(member.refused(ListTokens { org_id, include_revoked: false }).await, ErrorCode::Forbidden);

    // Past expiry is refused.
    let past = clock.now() - jiff::SignedDuration::from_secs(60);
    assert_eq!(owner.refused(CreateToken { org_id, name: "Past".into(), expires_at: Some(past) }).await, ErrorCode::Invalid);

    // Create an active token and an expiring token.
    let created = owner.call(CreateToken { org_id, name: "Okta Prod".into(), expires_at: None }).await.unwrap();
    assert!(created.token.expose().starts_with("rvsc_"));
    assert!(created.info.last_used_at.is_none());

    let expires_soon = clock.now() + jiff::SignedDuration::from_secs(60);
    let expiring = owner.call(CreateToken { org_id, name: "Temp".into(), expires_at: Some(expires_soon) }).await.unwrap();

    // Missing token and human session token are refused on all `/scim/v2/*` routes.
    let anon = ScimClient::anonymous(&addr);
    let err = assert_scim_json(anon.get("/ServiceProviderConfig").await, StatusCode::UNAUTHORIZED).await;
    assert_eq!(err["status"], "401");
    assert_eq!(err["schemas"][0], "urn:ietf:params:scim:api:messages:2.0:Error");

    let as_session = ScimClient::new(&addr, owner.token.clone().unwrap());
    assert_scim_json(as_session.get("/Users").await, StatusCode::UNAUTHORIZED).await;

    // SCIM token cannot call normal `/api/*` endpoints.
    let mut scim_as_api = Person::stranger(&addr);
    scim_as_api.token = Some(created.token.clone());
    assert_eq!(scim_as_api.refused(Me {}).await, ErrorCode::Unauthenticated);

    // Discovery endpoints work with a valid SCIM token.
    let scim = ScimClient::new(&addr, created.token.clone());
    let spc = assert_scim_json(scim.get("/ServiceProviderConfig").await, StatusCode::OK).await;
    assert_eq!(spc["patch"]["supported"], true);
    assert_eq!(spc["filter"]["supported"], true);
    assert_eq!(spc["meta"]["location"], "https://chat.acme.test/scim/v2/ServiceProviderConfig");

    let rtypes = assert_scim_json(scim.get("/ResourceTypes").await, StatusCode::OK).await;
    assert_eq!(rtypes["totalResults"], 2);
    let user_rt = assert_scim_json(scim.get("/ResourceTypes/User").await, StatusCode::OK).await;
    assert_eq!(user_rt["endpoint"], "/Users");
    assert_scim_json(scim.get("/ResourceTypes/Unknown").await, StatusCode::NOT_FOUND).await;

    let schemas = assert_scim_json(scim.get("/Schemas").await, StatusCode::OK).await;
    assert_eq!(schemas["totalResults"], 2);
    assert_scim_json(scim.get("/Schemas/urn:ietf:params:scim:schemas:core:2.0:User").await, StatusCode::OK).await;
    assert_scim_json(scim.get("/Schemas/urn:unknown").await, StatusCode::NOT_FOUND).await;

    // `last_used_at` is recorded on first use and throttled across quick calls.
    let listed = owner.call(ListTokens { org_id, include_revoked: false }).await.unwrap();
    let first_use = listed.tokens.iter().find(|t| t.id == created.info.id).unwrap().last_used_at.unwrap();
    clock.advance(Duration::from_secs(30));
    assert_scim_json(scim.get("/ServiceProviderConfig").await, StatusCode::OK).await;
    let listed_again = owner.call(ListTokens { org_id, include_revoked: false }).await.unwrap();
    assert_eq!(listed_again.tokens.iter().find(|t| t.id == created.info.id).unwrap().last_used_at, Some(first_use));

    // After the touch interval passes, `last_used_at` updates.
    clock.advance(Duration::from_secs(6 * 60));
    assert_scim_json(scim.get("/ServiceProviderConfig").await, StatusCode::OK).await;
    let listed_later = owner.call(ListTokens { org_id, include_revoked: false }).await.unwrap();
    assert!(listed_later.tokens.iter().find(|t| t.id == created.info.id).unwrap().last_used_at.unwrap() > first_use);

    // Expired token is refused once the clock passes `expires_at`.
    let expired_client = ScimClient::new(&addr, expiring.token);
    assert_scim_json(expired_client.get("/ServiceProviderConfig").await, StatusCode::UNAUTHORIZED).await;

    // Revoking a token immediately blocks it and records audit entries without any token secret.
    owner.call(RevokeToken { org_id, token: created.info.id }).await.unwrap();
    assert_scim_json(scim.get("/ServiceProviderConfig").await, StatusCode::UNAUTHORIZED).await;

    let without_revoked = owner.call(ListTokens { org_id, include_revoked: false }).await.unwrap();
    assert!(!without_revoked.tokens.iter().any(|t| t.id == created.info.id));
    let with_revoked = owner.call(ListTokens { org_id, include_revoked: true }).await.unwrap();
    assert!(with_revoked.tokens.iter().find(|t| t.id == created.info.id).unwrap().revoked_at.is_some());

    let audit = owner.call(ListAuditLog { after: None, limit: Some(50) }).await.unwrap();
    assert!(audit.entries.iter().any(|e| e.action == "scim.token_created"));
    assert!(audit.entries.iter().any(|e| e.action == "scim.token_revoked"));
    let audit_json = serde_json::to_string(&audit).unwrap();
    assert!(!audit_json.contains(created.token.expose()), "audit log must never contain raw SCIM tokens");
}

/// User create, attribute mapping, retried create `409 uniqueness`, preserving a person's own
/// later edits across unchanged syncs, and applying only changed provider fields.
#[sqlx::test]
async fn user_create_retry_conflict_and_preserve_later_edits(db: PgPool) {
    let clock = Clock::default();
    let addr = serve_scim(db, vec![("acme".into(), "acme.com".into())], clock, LimitRules::default()).await;

    let mut owner = sign_up_email(&addr, "owner@acme.com", "Owner").await;
    owner.workspace = Some(owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap());
    let (_, ws_id, token) = setup_org_scim(&owner, "acme.com", "Okta").await;
    let scim = ScimClient::new(&addr, token);

    // Create a user with all mapped SCIM attributes.
    let create_body = json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"],
        "userName": "alice@acme.com",
        "externalId": "okta-u-1",
        "name": { "givenName": "Alice", "familyName": "Lovelace" },
        "displayName": "Alice",
        "title": "Engineer",
        "timezone": "America/New_York",
        "active": true,
        "emails": [{ "value": "alice@acme.com", "type": "work", "primary": true }],
        "phoneNumbers": [{ "value": "+1-555-0100", "type": "work", "primary": true }]
    });
    let resp = scim.post("/Users", &create_body).await;
    assert!(resp.headers().get("location").is_some());
    let created = assert_scim_json(resp, StatusCode::CREATED).await;
    let user_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["userName"], "alice@acme.com");
    assert_eq!(created["externalId"], "okta-u-1");
    assert_eq!(created["name"]["formatted"], "Alice Lovelace");
    assert_eq!(created["name"]["givenName"], "Alice");
    assert_eq!(created["name"]["familyName"], "Lovelace");
    assert_eq!(created["displayName"], "Alice");
    assert_eq!(created["title"], "Engineer");
    assert_eq!(created["timezone"], "America/New_York");
    assert_eq!(created["phoneNumbers"][0]["value"], "+1-555-0100");
    assert_eq!(created["active"], true);

    // Retried create returns 409 uniqueness and does not make duplicates.
    let dup = assert_scim_json(scim.post("/Users", &create_body).await, StatusCode::CONFLICT).await;
    assert_eq!(dup["scimType"], "uniqueness");

    // Same externalId with another email also returns 409 uniqueness.
    let dup_ext = assert_scim_json(
        scim.post(
            "/Users",
            &json!({
                "userName": "alice2@acme.com",
                "externalId": "okta-u-1",
                "active": true
            }),
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(dup_ext["scimType"], "uniqueness");

    // Verify Alice appears in the default workspace with all mapped profile fields.
    let boot = owner.boot().await;
    let alice_member = boot.members.iter().find(|m| m.display_name == "Alice").unwrap().clone();
    assert_eq!(alice_member.full_name, "Alice Lovelace");
    assert_eq!(alice_member.title, "Engineer");
    assert_eq!(alice_member.phone, "+1-555-0100");
    assert_eq!(alice_member.time_zone.as_deref(), Some("America/New_York"));
    assert!(!alice_member.deactivated);

    // Admin updates Alice's display name and title (simulating a later profile edit in Rivet).
    owner
        .call(UpdateProfile {
            member: Some(alice_member.id),
            display_name: Some("Ali".into()),
            full_name: None,
            title: Some("Lead Engineer".into()),
            pronouns: None,
            phone: None,
            time_zone: None,
        })
        .await
        .unwrap();

    // Periodic PUT from the provider with the SAME values it sent originally must KEEP Ali's edits.
    let after_same_put = assert_scim_json(scim.put(&format!("/Users/{user_id}"), &create_body).await, StatusCode::OK).await;
    assert_eq!(after_same_put["displayName"], "Ali");
    assert_eq!(after_same_put["title"], "Lead Engineer");

    let boot_after_same = owner.boot().await;
    let kept = boot_after_same.members.iter().find(|m| m.id == alice_member.id).unwrap();
    assert_eq!(kept.display_name, "Ali");
    assert_eq!(kept.title, "Lead Engineer");

    // Provider sends a CHANGED title ("Principal Engineer") while displayName stays "Alice":
    // title updates, while Ali's display_name edit is still preserved.
    let mut changed_put = create_body.clone();
    changed_put["title"] = json!("Principal Engineer");
    changed_put["timezone"] = json!("Europe/London");
    let after_changed = assert_scim_json(scim.put(&format!("/Users/{user_id}"), &changed_put).await, StatusCode::OK).await;
    assert_eq!(after_changed["displayName"], "Ali");
    assert_eq!(after_changed["title"], "Principal Engineer");
    assert_eq!(after_changed["timezone"], "Europe/London");

    let boot_after_changed = owner.boot().await;
    let updated = boot_after_changed.members.iter().find(|m| m.id == alice_member.id).unwrap();
    assert_eq!(updated.display_name, "Ali");
    assert_eq!(updated.title, "Principal Engineer");
    assert_eq!(updated.time_zone.as_deref(), Some("Europe/London"));
    let _ = ws_id;
}

/// Linking an existing unconfirmed account wipes attacker credentials and closes attacker sessions
/// and gateways (matching first OpenID Connect sign-in).
#[sqlx::test]
async fn linking_unconfirmed_account_blocks_takeover(db: PgPool) {
    let clock = Clock::default();
    let addr = serve_scim(db, vec![("acme".into(), "acme.com".into())], clock, LimitRules::default()).await;

    let mut owner = sign_up_email(&addr, "owner@acme.com", "Owner").await;
    owner.workspace = Some(owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap());
    let (_, _, token) = setup_org_scim(&owner, "acme.com", "Okta").await;
    let scim = ScimClient::new(&addr, token);

    // Stranger squats on `victim@acme.com` without confirming the email, and joins an unrelated
    // workspace so they can open a live gateway connection.
    let mut squatter = sign_up_email(&addr, "victim@acme.com", "Squatter").await;
    squatter.workspace = Some(squatter.call(Create { name: "Other".into(), org_id: None }).await.unwrap());
    let mut squatter_gw = squatter.listen().await;

    // SCIM provisions `victim@acme.com` for Acme (verified domain).
    let created = assert_scim_json(
        scim.post(
            "/Users",
            &json!({
                "userName": "victim@acme.com",
                "externalId": "okta-victim",
                "name": { "givenName": "Real", "familyName": "Victim" },
                "active": true
            }),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(created["active"], true);

    // Squatter's gateway closes, session is dead, and password sign-in no longer works.
    let _ = squatter_gw.next_close().await;
    assert_eq!(squatter.refused(Me {}).await, ErrorCode::Unauthenticated);
    assert_eq!(
        Person::stranger(&addr).refused(SignIn { email: "victim@acme.com".into(), password: Secret::new(PASSWORD) }).await,
        ErrorCode::Unauthenticated
    );
}

/// Deactivation (`active: false` with Entra string `"False"`, and `DELETE`) across multiple org
/// workspaces, reactivation (`active: true`), last-owner `409` protection, and non-interference
/// with workspaces and gateways belonging to another organisation.
#[sqlx::test]
async fn deactivate_reactivate_delete_last_owner_and_other_org_isolation(db: PgPool) {
    let clock = Clock::default();
    let mailbox = MailBox::new();
    let addr = serve_scim_with_mailer(
        db,
        vec![("acme".into(), "acme.com".into()), ("beta".into(), "beta.com".into())],
        clock,
        LimitRules::default(),
        Mailer::folder(mailbox.path()).unwrap(),
    )
    .await;

    // Acme has two workspaces (`ws1` default and `ws2`).
    let mut acme_owner = sign_up_email(&addr, "owner@acme.com", "Acme Owner").await;
    let _ = mailbox.next_email().await;
    let ws1 = acme_owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let acme_org = ws1.workspace.org_id;
    acme_owner.workspace = Some(ws1.clone());
    let ws2 = acme_owner.call(Create { name: "Acme Labs".into(), org_id: Some(acme_org) }).await.unwrap();
    let (_, _, acme_token) = setup_org_scim(&acme_owner, "acme.com", "Entra").await;
    let acme_scim = ScimClient::new(&addr, acme_token);

    // Beta is a completely separate organisation.
    let mut beta_owner = sign_up_email(&addr, "boss@beta.com", "Beta Owner").await;
    let _ = mailbox.next_email().await;
    let beta_ws = beta_owner.call(Create { name: "Beta".into(), org_id: None }).await.unwrap();
    beta_owner.workspace = Some(beta_ws.clone());
    let (_, _, beta_token) = setup_org_scim(&beta_owner, "beta.com", "Beta SCIM").await;
    let beta_scim = ScimClient::new(&addr, beta_token);

    // Carol (`carol@acme.com`) confirms her email, then joins Acme ws1, Acme ws2, AND Beta's workspace.
    let carol = sign_up_email(&addr, "carol@acme.com", "Carol").await;
    let carol_code = extract_code(&mailbox.next_email().await);
    carol.call(VerifyEmail { code: Secret::new(carol_code) }).await.unwrap();
    let inv1 = acme_owner.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    let carol_ws1 = carol.call(AcceptInvite { code: inv1.code }).await.unwrap();
    let mut acme_owner_ws2 = acme_owner.clone();
    acme_owner_ws2.workspace = Some(ws2.clone());
    let inv2 = acme_owner_ws2.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    let carol_ws2 = carol.call(AcceptInvite { code: inv2.code }).await.unwrap();
    let inv_beta = beta_owner.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    let carol_beta = carol.call(AcceptInvite { code: inv_beta.code }).await.unwrap();

    // Link Carol (confirmed account) via SCIM POST: keeps her session active while linking her.
    let carol_scim = assert_scim_json(
        acme_scim
            .post(
                "/Users",
                &json!({
                    "userName": "carol@acme.com",
                    "externalId": "entra-carol",
                    "displayName": "Carol",
                    "active": "True"
                }),
            )
            .await,
        StatusCode::CREATED,
    )
    .await;
    let carol_id = carol_scim["id"].as_str().unwrap().to_owned();

    // Open Carol's gateways in Acme ws1 and ws2 BEFORE opening Beta's listener so presence signals
    // do not disturb `assert_quiet` on Beta's gateway.
    let mut carol_in_ws1 = carol.clone();
    carol_in_ws1.workspace = Some(carol_ws1);
    let mut carol_gw_ws1 = carol_in_ws1.listen().await;

    let mut carol_in_ws2 = carol.clone();
    carol_in_ws2.workspace = Some(carol_ws2);
    let mut carol_gw_ws2 = carol_in_ws2.listen().await;

    let mut carol_in_beta = carol.clone();
    carol_in_beta.workspace = Some(carol_beta);
    let mut carol_gw_beta = carol_in_beta.listen().await;

    // Entra-shaped PATCH with capitalized `Replace`, pathless object, and string `"False"`.
    let deactivated = assert_scim_json(
        acme_scim
            .patch(
                &format!("/Users/{carol_id}"),
                &json!({
                    "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
                    "Operations": [
                        { "op": "Replace", "value": { "active": "False" } }
                    ]
                }),
            )
            .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(deactivated["active"], false);

    // Carol's Acme ws1 and ws2 gateways close immediately.
    let _ = carol_gw_ws1.next_close().await;
    let _ = carol_gw_ws2.next_close().await;

    // Carol's Beta workspace and gateway are completely untouched!
    carol_gw_beta.assert_quiet().await;
    let beta_boot = carol_in_beta.boot().await;
    assert!(!beta_boot.members.iter().find(|m| m.id == beta_boot.me).unwrap().deactivated);
    carol_gw_beta.close().await;

    // Reactivate Carol via SCIM PATCH (`active: true`) -> back in both Acme workspaces!
    let reactivated = assert_scim_json(
        acme_scim
            .patch(
                &format!("/Users/{carol_id}"),
                &json!({
                    "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
                    "Operations": [
                        { "op": "Replace", "path": "active", "value": true }
                    ]
                }),
            )
            .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(reactivated["active"], true);
    let _ = carol_in_ws1.boot().await;
    let _ = carol_in_ws2.boot().await;

    // A user belonging ONLY to Acme loses their login session and gateway on DELETE /Users/{id}.
    let mut dave = sign_up_email(&addr, "dave@acme.com", "Dave").await;
    let inv_dave = acme_owner.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    dave.workspace = Some(dave.call(AcceptInvite { code: inv_dave.code }).await.unwrap());
    let mut dave_gw = dave.listen().await;
    let dave_id = dave.call(Me {}).await.unwrap().account.id;

    let del_resp = acme_scim.delete(&format!("/Users/{dave_id}")).await;
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);
    let _ = dave_gw.next_close().await;
    assert_eq!(dave.refused(Me {}).await, ErrorCode::Unauthenticated);

    // Refused: deactivating the last active owner of a workspace returns 409 Conflict with a clear detail.
    let owner_id = acme_owner.call(Me {}).await.unwrap().account.id;
    let owner_del = assert_scim_json(acme_scim.delete(&format!("/Users/{owner_id}")).await, StatusCode::CONFLICT).await;
    assert_eq!(owner_del["status"], "409");
    assert!(owner_del["detail"].as_str().unwrap().to_ascii_lowercase().contains("owner"));
    // Owner is still active in both Acme workspaces.
    let _ = acme_owner.boot().await;
    let _ = acme_owner_ws2.boot().await;

    // Refused: unverified domain on POST /Users -> 403 Forbidden.
    assert_scim_json(
        acme_scim.post("/Users", &json!({ "userName": "stranger@unverified.example", "active": true })).await,
        StatusCode::FORBIDDEN,
    )
    .await;

    // Refused: Beta SCIM cannot read, patch, or delete Acme's user (even though Carol is in Beta's workspace,
    // because `acme.com` is NOT one of Beta's verified domains!).
    assert_scim_json(beta_scim.get(&format!("/Users/{carol_id}")).await, StatusCode::NOT_FOUND).await;
    assert_scim_json(
        beta_scim
            .patch(&format!("/Users/{carol_id}"), &json!({ "Operations": [{ "op": "Replace", "path": "active", "value": false }] }))
            .await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_scim_json(beta_scim.delete(&format!("/Users/{carol_id}")).await, StatusCode::NOT_FOUND).await;
}

/// Groups: create, unique numbered handles, never silently taking over human-made groups,
/// Okta/Entra PATCH (`Add`/`Replace`/`Remove`, `members[value eq "..."]`, pathless `Replace`),
/// refusing out-of-organisation members, cross-org isolation, and DELETE.
#[sqlx::test]
async fn groups_lifecycle_handles_human_isolation_and_patch_variants(db: PgPool) {
    let clock = Clock::default();
    let addr =
        serve_scim(db, vec![("acme".into(), "acme.com".into()), ("beta".into(), "beta.com".into())], clock, LimitRules::default()).await;

    let mut acme_owner = sign_up_email(&addr, "owner@acme.com", "Owner").await;
    acme_owner.workspace = Some(acme_owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap());
    let (_, _, acme_token) = setup_org_scim(&acme_owner, "acme.com", "Okta").await;
    let acme_scim = ScimClient::new(&addr, acme_token);

    let mut beta_owner = sign_up_email(&addr, "boss@beta.com", "Boss").await;
    beta_owner.workspace = Some(beta_owner.call(Create { name: "Beta".into(), org_id: None }).await.unwrap());
    let (_, _, beta_token) = setup_org_scim(&beta_owner, "beta.com", "Beta").await;
    let beta_scim = ScimClient::new(&addr, beta_token);
    let beta_user_id = beta_owner.call(Me {}).await.unwrap().account.id;

    // Provision two Acme users via SCIM.
    let u1 =
        assert_scim_json(acme_scim.post("/Users", &json!({ "userName": "u1@acme.com", "displayName": "U1" })).await, StatusCode::CREATED)
            .await;
    let u2 =
        assert_scim_json(acme_scim.post("/Users", &json!({ "userName": "u2@acme.com", "displayName": "U2" })).await, StatusCode::CREATED)
            .await;
    let u1_id = u1["id"].as_str().unwrap().to_owned();
    let u2_id = u2["id"].as_str().unwrap().to_owned();

    // A human creates a group called "Design" (handle `design`).
    let human_group = acme_owner
        .call(CreateGroup {
            name: "Design".into(),
            handle: "design".into(),
            description: "Human group".into(),
            default_channels: vec![],
            members: vec![acme_owner.member()],
        })
        .await
        .unwrap();

    // SCIM lookup by displayName must NOT return or take over the human-made group.
    let search_design = assert_scim_json(acme_scim.get("/Groups?filter=displayName%20eq%20%22Design%22").await, StatusCode::OK).await;
    assert_eq!(search_design["totalResults"], 0);

    // SCIM POST /Groups with displayName "Design" creates a separate group with numbered handle `design-2`.
    let scim_design = assert_scim_json(
        acme_scim
            .post(
                "/Groups",
                &json!({
                    "schemas": ["urn:ietf:params:scim:schemas:core:2.0:Group"],
                    "displayName": "Design",
                    "externalId": "okta-g-design",
                    "members": [{ "value": u1_id }]
                }),
            )
            .await,
        StatusCode::CREATED,
    )
    .await;
    let scim_group_id: GroupId = scim_design["id"].as_str().unwrap().parse().unwrap();
    assert_ne!(scim_group_id, human_group.id);
    assert_eq!(scim_design["externalId"], "okta-g-design");
    assert_eq!(scim_design["members"].as_array().unwrap().len(), 1);

    // Check handles in Rivet: human group keeps `design` and its original member; SCIM group got `design-2`.
    let all_groups = acme_owner.call(ListGroups { include_disabled: false }).await.unwrap().groups;
    let human_after = all_groups.iter().find(|g| g.id == human_group.id).unwrap();
    let scim_after = all_groups.iter().find(|g| g.id == scim_group_id).unwrap();
    assert_eq!(human_after.handle, "design");
    assert_eq!(human_after.member_count, 1);
    assert_eq!(scim_after.handle, "design-2");
    assert_eq!(scim_after.member_count, 1);

    // Reserved name ("channel") gets a valid numbered handle (`channel-2`).
    let reserved_group = assert_scim_json(
        acme_scim.post("/Groups", &json!({ "displayName": "channel", "externalId": "okta-g-channel" })).await,
        StatusCode::CREATED,
    )
    .await;
    let reserved_id: GroupId = reserved_group["id"].as_str().unwrap().parse().unwrap();
    let reserved_rivet = acme_owner.call(ListGroups { include_disabled: false }).await.unwrap().groups;
    assert_eq!(reserved_rivet.iter().find(|g| g.id == reserved_id).unwrap().handle, "channel-2");

    // Retried POST with same externalId or same SCIM displayName returns 409 uniqueness.
    let dup_group = assert_scim_json(
        acme_scim.post("/Groups", &json!({ "displayName": "Design", "externalId": "okta-g-design" })).await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(dup_group["scimType"], "uniqueness");

    // Refused: adding a user from another organisation fails with 400 invalidValue.
    let bad_member = assert_scim_json(
        acme_scim
            .patch(
                &format!("/Groups/{scim_group_id}"),
                &json!({
                    "Operations": [{ "op": "Add", "path": "members", "value": [{ "value": beta_user_id }] }]
                }),
            )
            .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(bad_member["scimType"], "invalidValue");

    // Entra/Okta PATCH: capitalized `Add` to add u2, then `Remove` with `members[value eq "..."]`
    // to remove u1, plus pathless `Replace` to rename the group.
    let patched = assert_scim_json(
        acme_scim
            .patch(
                &format!("/Groups/{scim_group_id}"),
                &json!({
                    "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
                    "Operations": [
                        { "op": "Add", "path": "members", "value": [{ "value": u2_id }] },
                        { "op": "Remove", "path": format!("members[value eq \"{u1_id}\"]") },
                        { "op": "Replace", "value": { "displayName": "Product Design" } }
                    ]
                }),
            )
            .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(patched["displayName"], "Product Design");
    let members = patched["members"].as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["value"], u2_id);

    // Confirm Rivet's `groups.members` reflects exactly u2.
    let gm = acme_owner.call(GroupMembers { group: scim_group_id, query: String::new(), after: None }).await.unwrap();
    assert_eq!(gm.members.len(), 1);

    // Beta SCIM cannot read, modify, or delete Acme's group.
    assert_scim_json(beta_scim.get(&format!("/Groups/{scim_group_id}")).await, StatusCode::NOT_FOUND).await;
    assert_scim_json(beta_scim.delete(&format!("/Groups/{scim_group_id}")).await, StatusCode::NOT_FOUND).await;

    // DELETE disables the group and returns 204; subsequent GET returns 404.
    assert_eq!(acme_scim.delete(&format!("/Groups/{scim_group_id}")).await.status(), StatusCode::NO_CONTENT);
    assert_scim_json(acme_scim.get(&format!("/Groups/{scim_group_id}")).await, StatusCode::NOT_FOUND).await;
    let active_groups = acme_owner.call(ListGroups { include_disabled: false }).await.unwrap().groups;
    assert!(!active_groups.iter().any(|g| g.id == scim_group_id));
}

/// Filters (`and`-joined `eq` across all required attributes) and stable pagination (`startIndex`,
/// `count`, `count=0`, and invalid filter errors) on both `/Users` and `/Groups`.
#[sqlx::test]
async fn filters_and_stable_pagination(db: PgPool) {
    let clock = Clock::default();
    let addr = serve_scim(db, vec![("acme".into(), "acme.com".into())], clock, LimitRules::default()).await;

    let mut owner = sign_up_email(&addr, "owner@acme.com", "Owner").await;
    owner.workspace = Some(owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap());
    let (_, _, token) = setup_org_scim(&owner, "acme.com", "Okta").await;
    let scim = ScimClient::new(&addr, token);

    let mut ids = Vec::new();
    for (idx, (email, ext, disp)) in
        [("ada@acme.com", "ext-ada", "Ada"), ("grace@acme.com", "ext-grace", "Grace"), ("linus@acme.com", "ext-linus", "Linus")]
            .into_iter()
            .enumerate()
    {
        let u = assert_scim_json(
            scim.post(
                "/Users",
                &json!({
                    "userName": email,
                    "externalId": ext,
                    "displayName": disp,
                    "title": format!("Role {idx}")
                }),
            )
            .await,
            StatusCode::CREATED,
        )
        .await;
        ids.push(u["id"].as_str().unwrap().to_owned());
    }

    // Filter by userName, externalId, id, emails.value, and displayName joined with `and`.
    let q = url::form_urlencoded::Serializer::new(String::new())
        .append_pair(
            "filter",
            &format!(
                "userName eq \"ada@acme.com\" and externalId eq \"ext-ada\" and id eq \"{}\" and emails.value eq \"ADA@ACME.COM\" and displayName eq \"Ada\"",
                ids[0]
            ),
        )
        .finish();
    let filtered = assert_scim_json(scim.get(&format!("/Users?{q}")).await, StatusCode::OK).await;
    assert_eq!(filtered["totalResults"], 1);
    assert_eq!(filtered["Resources"][0]["id"], ids[0]);

    // Unsupported filter returns 400 invalidFilter.
    let bad_filter = assert_scim_json(scim.get("/Users?filter=userName%20or%20id").await, StatusCode::BAD_REQUEST).await;
    assert_eq!(bad_filter["scimType"], "invalidFilter");

    // Stable pagination: owner + 3 provisioned users = 4 total; page in chunks of 2.
    let page1 = assert_scim_json(scim.get("/Users?startIndex=1&count=2").await, StatusCode::OK).await;
    let page2 = assert_scim_json(scim.get("/Users?startIndex=3&count=2").await, StatusCode::OK).await;
    assert_eq!(page1["totalResults"], 4);
    assert_eq!(page1["itemsPerPage"], 2);
    assert_eq!(page2["totalResults"], 4);
    assert_eq!(page2["itemsPerPage"], 2);
    let mut seen: Vec<String> = page1["Resources"]
        .as_array()
        .unwrap()
        .iter()
        .chain(page2["Resources"].as_array().unwrap().iter())
        .map(|u| u["id"].as_str().unwrap().to_owned())
        .collect();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 4);

    // count=0 returns totalResults with empty Resources.
    let zero = assert_scim_json(scim.get("/Users?count=0").await, StatusCode::OK).await;
    assert_eq!(zero["totalResults"], 4);
    assert_eq!(zero["itemsPerPage"], 0);
    assert_eq!(zero["Resources"].as_array().unwrap().len(), 0);

    // Group filters (`displayName eq`, `externalId eq`, `id eq`, joined with `and`).
    let g1 =
        assert_scim_json(scim.post("/Groups", &json!({ "displayName": "Backend", "externalId": "g-be" })).await, StatusCode::CREATED).await;
    let g1_id = g1["id"].as_str().unwrap();
    let gq = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("filter", &format!("displayName eq \"backend\" and externalId eq \"g-be\" and id eq \"{g1_id}\""))
        .finish();
    let g_filtered = assert_scim_json(scim.get(&format!("/Groups?{gq}")).await, StatusCode::OK).await;
    assert_eq!(g_filtered["totalResults"], 1);
    assert_eq!(g_filtered["Resources"][0]["id"], g1_id);
}

/// Limits: per-token rate limit (`429`), request body cap (`413`), group member cap (`400 tooMany`),
/// and rejecting unauthenticated callers (`401`) before reading an oversized body.
#[sqlx::test]
async fn limits_rate_body_members_and_auth_before_body(db: PgPool) {
    let clock = Clock::default();
    let limits = LimitRules { scim_token: Rule { max: 3, window: Duration::from_secs(60) }, ..LimitRules::default() };
    let addr = serve_scim(db, vec![("acme".into(), "acme.com".into())], clock, limits).await;

    let mut owner = sign_up_email(&addr, "owner@acme.com", "Owner").await;
    owner.workspace = Some(owner.call(Create { name: "Acme".into(), org_id: None }).await.unwrap());
    let (_, _, token) = setup_org_scim(&owner, "acme.com", "Okta").await;
    let scim = ScimClient::new(&addr, token);

    // Unauthenticated request with a huge Content-Length and ZERO body bytes sent must be rejected
    // immediately with 401 without waiting for or reading a single byte of the body.
    let oversized_len = MAX_SCIM_BODY + 1024;
    let mut unauth_stream = TcpStream::connect(&addr).await.unwrap();
    unauth_stream
        .write_all(
            format!(
                "POST /scim/v2/Users HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/scim+json\r\nContent-Length: {oversized_len}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut unauth_raw = Vec::new();
    timeout(PATIENCE, unauth_stream.read_to_end(&mut unauth_raw)).await.unwrap().unwrap();
    let unauth_text = String::from_utf8_lossy(&unauth_raw);
    assert!(unauth_text.starts_with("HTTP/1.1 401 "), "expected immediate 401 before body, got: {unauth_text}");
    assert!(unauth_text.contains("application/scim+json"));

    // Request 1: Authenticated request declaring an oversized body gets 413 Payload Too Large.
    let mut auth_stream = TcpStream::connect(&addr).await.unwrap();
    auth_stream
        .write_all(
            format!(
                "POST /scim/v2/Users HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nContent-Type: application/scim+json\r\nContent-Length: {oversized_len}\r\nConnection: close\r\n\r\n",
                scim.token.as_ref().unwrap().expose()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut auth_raw = Vec::new();
    timeout(PATIENCE, auth_stream.read_to_end(&mut auth_raw)).await.unwrap().unwrap();
    let auth_text = String::from_utf8_lossy(&auth_raw);
    assert!(auth_text.starts_with("HTTP/1.1 413 "), "expected 413 on oversized body, got: {auth_text}");
    assert!(auth_text.contains("application/scim+json"));

    // Request 2: Group with more than MAX_SCIM_GROUP_MEMBERS entries gets 400 tooMany.
    let too_many_members: Vec<Value> = (0..=MAX_SCIM_GROUP_MEMBERS).map(|_| json!({ "value": AccountId::new().to_string() })).collect();
    let over_cap = assert_scim_json(
        scim.post("/Groups", &json!({ "displayName": "Huge", "members": too_many_members })).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(over_cap["scimType"], "tooMany");

    // Request 3: succeeds (3 of 3 allowed in window).
    assert_scim_json(scim.get("/ServiceProviderConfig").await, StatusCode::OK).await;

    // Request 4: exceeds per-token rate limit -> 429 Too Many Requests.
    let limited = assert_scim_json(scim.get("/ServiceProviderConfig").await, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(limited["status"], "429");
}
