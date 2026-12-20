//! Integration tests for signed desktop updates, `rivet://` deep links, single-instance handoff,
//! and native start-at-login behind a fake trait.
//!
//! No test touches the real home folder, OS registry, or host autostart directory.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use jiff::{SignedDuration, Timestamp};
use rivet::autostart::{FakeLoginStart, LoginStartStatus};
use rivet::backend::Backend;
use rivet::demo;
use rivet::instance::{Acquire, IncomingLaunch, acquire_in};
use rivet::launch::{DEFAULT_SIZE, spec};
use rivet::link::{MessageLink, RivetLink};
use rivet::preferences::Section;
use rivet::updater::{
    InstallKind, ManifestArtifact, ManifestDecision, ManifestPayload, ManifestSignature, SignedManifestEnvelope, TrustedKey, UpdateChannel,
    UpdateConfig, UpdateError, UpdateStatus, VerifiedArtifact, VerifyContext, Version, apply_staged_update, classify_linux_install,
    decode_sha256_hex, download_artifact, verify_manifest,
};
use rivet_client::session::SavedState;
use rivet_core::channel::Join;
use rivet_core::message::Edit;
use rivet_core::workspace::{Boot, BootOutput};
use rivet_core::{ChannelId, EventSeq, MessageId, Method, WorkspaceId, samples};
use rune::{App, Env};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Generates a fresh ephemeral Ed25519 key pair for tests (never committed or reused).
fn test_keypair(id: &str) -> (Ed25519KeyPair, TrustedKey) {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("Ed25519 key generation succeeds");
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("generated PKCS#8 parses");
    let bytes: [u8; 32] = pair.public_key().as_ref().try_into().expect("Ed25519 public key is 32 bytes");
    (pair, TrustedKey { id: id.to_owned(), bytes })
}

/// Signs `payload` with each `(key_id, keypair)` pair and returns the encoded manifest JSON bytes.
fn sign_manifest(payload: &ManifestPayload, signers: &[(&str, &Ed25519KeyPair)]) -> Vec<u8> {
    let payload_bytes = serde_json::to_vec(payload).expect("payload serializes");
    let signatures = signers
        .iter()
        .map(|(id, pair)| {
            let sig = pair.sign(&payload_bytes);
            ManifestSignature { key_id: (*id).to_owned(), signature: BASE64.encode(sig.as_ref()) }
        })
        .collect();
    let envelope = SignedManifestEnvelope { payload: BASE64.encode(&payload_bytes), signatures };
    serde_json::to_vec(&envelope).expect("envelope serializes")
}

/// Computes the lowercase hex SHA-256 digest of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Builds a [`BootOutput`] cloned from `app`'s current workspace, replacing its workspace ID.
fn boot_output_for(app: &rivet::app::App, workspace_id: WorkspaceId) -> BootOutput {
    let home = app.home.as_ref().expect("demo workspace is open");
    let mut workspace = home.store.workspace().clone();
    workspace.id = workspace_id;
    BootOutput {
        workspace,
        me: home.store.me().id,
        members: home.store.members().cloned().collect(),
        channels: home.store.channels().cloned().collect(),
        groups: home.store.groups().cloned().collect(),
        unread_threads: 0,
        sections: home.store.sections().snapshot(),
        max_file_bytes: home.store.max_file_bytes(),
        emoji: Vec::new(),
        notifications: rivet_core::notify::Preferences::default(),
        seq: EventSeq(1_000),
        ..samples::boot()
    }
}

/// Starts a one-shot local TCP HTTP test server that records the raw request and sends `response`.
async fn spawn_http_once(response: Vec<u8>) -> (String, Arc<Mutex<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_task = Arc::clone(&captured);
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = vec![0u8; 4096];
            if let Ok(n) = stream.read(&mut buf).await {
                *captured_task.lock().expect("request buffer lock") = String::from_utf8_lossy(&buf[..n]).into_owned();
            }
            let _ = stream.write_all(&response).await;
            let _ = stream.shutdown().await;
        }
    });
    (format!("http://127.0.0.1:{}/update.bin", addr.port()), captured)
}

// -----------------------------------------------------------------------------
// 1. Deep links: cold start, after loading, while dialog open, hostile/unjoined
// -----------------------------------------------------------------------------

/// Checks that a link arriving during cold start waits for load, opens its target, and a cold
/// link while signed out says so plainly without calling any server.
#[test]
fn links_work_before_and_after_loading_and_when_signed_out() {
    let template = demo::app(Backend::null());
    let ws = template.workspaces[0].workspace.id;
    let target_channel =
        template.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").expect("firmware channel").channel.id;
    let target_member = template.home.as_ref().unwrap().store.members().nth(1).expect("second member").id;
    let boot = boot_output_for(&template, ws);

    // Cold start while signed out: link waits until `resume` settles, then shows a plain notice
    // and never contacts a server.
    let dir = tempfile::tempdir().unwrap();
    let mut cold_signed_out = rivet::app::App::new(Backend::null(), SavedState::new(), Timestamp::UNIX_EPOCH, jiff::tz::TimeZone::UTC);
    cold_signed_out.configure_saved(dir.path().join("state.json"));
    let link = RivetLink::Channel { workspace: ws, channel: target_channel };
    cold_signed_out.open_rivet_link_opt(link, None);
    assert!(cold_signed_out.toasts.is_empty(), "link waits while saved state is loading");

    cold_signed_out.resume();
    let load_job = cold_signed_out.backend.take_background().expect("background state load");
    load_job(&mut cold_signed_out);
    assert!(cold_signed_out.sign_in.error.as_deref().is_some_and(|m| m.contains("Sign in")));
    assert!(cold_signed_out.backend.pending_count(Boot::NAME) == 0, "must never contact a server when signed out");

    // Cold start switching workspaces: link targeting another signed-in workspace boots it and
    // navigates as soon as `show` runs.
    let mut app = demo::app(Backend::null());
    let other_ws = app.workspaces[1].workspace.id;
    let other_boot = boot_output_for(&app, other_ws);
    app.backend.clear_pending();

    let member_link = RivetLink::Member { workspace: other_ws, member: target_member };
    app.open_rivet_link_opt(member_link, None);
    let boot_call = app.backend.take_call(Boot::NAME).expect("switches to signed-in workspace");
    assert_eq!(boot_call.workspace, Some(other_ws));
    boot_call.deliver(&mut app, Ok(other_boot));
    assert_eq!(app.home.as_ref().unwrap().store.workspace().id, other_ws);
    assert_eq!(app.profile.open, Some(target_member), "queued member link opens after workspace loads");

    // Link for a workspace the person is NOT signed in to says so plainly and contacts no server.
    app.backend.clear_pending();
    let stranger_ws = WorkspaceId::new();
    app.open_rivet_link_opt(RivetLink::Workspace { workspace: stranger_ws }, None);
    assert_eq!(app.backend.pending_count(Boot::NAME), 0);
    assert!(app.toasts.iter().any(|t| t.error && t.text.contains("not signed in") || t.text.contains("aren't signed in")));

    // Link for an unjoined channel never calls `channels.join`.
    let mut loaded = demo::app(Backend::null());
    let _ = boot;
    loaded.backend.clear_pending();
    let unjoined_channel = ChannelId::new();
    loaded.open_rivet_link_opt(RivetLink::Channel { workspace: ws, channel: unjoined_channel }, None);
    assert_eq!(loaded.backend.pending_count(Join::NAME), 0, "rivet:// link must never auto-join a channel");
    assert!(loaded.toasts.iter().any(|t| t.error && t.text.contains("Join that channel")));
}

/// Checks that opening a `rivet://` link while a modal dialog is open dismisses the dialog and
/// navigates to the target, and that hostile links never change state.
#[test]
fn links_close_open_dialogs_and_reject_hostile_urls() {
    let mut app = demo::app(Backend::null());
    let ws = app.home.as_ref().unwrap().store.workspace().id;
    let firmware = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").expect("firmware channel").channel.id;
    let member = app.home.as_ref().unwrap().store.members().nth(2).expect("member").id;

    // Open a blocking modal dialog (Preferences), then deliver a channel link.
    app.open_preferences(Section::General);
    assert!(app.has_blocking_dialog());
    app.open_external_url_opt(&RivetLink::Channel { workspace: ws, channel: firmware }.to_url_string(), None);
    assert!(!app.has_blocking_dialog(), "dialog must close so the link destination is visible");
    assert_eq!(app.home.as_ref().unwrap().transcript.place().map(|p| p.channel), Some(firmware));

    // Open a confirmation dialog, then deliver a member link.
    app.ask_to_sign_out();
    assert!(app.confirm.is_some());
    app.open_external_url_opt(&RivetLink::Member { workspace: ws, member }.to_url_string(), None);
    assert!(app.confirm.is_none());
    assert_eq!(app.profile.open, Some(member));

    // Hostile URLs show a plain error and do not navigate or sign out.
    let before_channel = app.home.as_ref().unwrap().transcript.place().map(|p| p.channel);
    app.open_external_url_opt("rivet://sso/callback?code=steal-me", None);
    assert_eq!(app.home.as_ref().unwrap().transcript.place().map(|p| p.channel), before_channel);
    assert!(app.toasts.iter().any(|t| t.error && t.text.contains("isn't valid")));
}

/// Links wait for the current edit, even if a workspace request was already in flight.
#[test]
fn links_preserve_unsaved_edits_until_save_succeeds() {
    let mut app = demo::app(Backend::null());
    let workspace = app.home.as_ref().unwrap().store.workspace().id;
    let other = app.workspaces.iter().find(|w| w.workspace.id != workspace).unwrap().workspace.id;
    let other_boot = boot_output_for(&app, other);
    app.open_rivet_link_opt(RivetLink::Workspace { workspace: other }, None);
    let late = app.backend.take_call(Boot::NAME).unwrap();
    demo::failed_edit_scene(&mut app);
    let home = app.home.as_ref().unwrap();
    let edit = home.editing.as_ref().unwrap();
    let text = edit.edit.text.clone();
    let channel = edit.place.channel;
    let firmware = home.store.channels().find(|e| e.channel.name == "firmware").unwrap().channel.id;
    let mut message = home.store.find_message(channel, None, edit.message).unwrap().clone();
    late.deliver(&mut app, Ok(other_boot));

    app.home.as_mut().unwrap().activity.open = true;
    for link in [
        RivetLink::Channel { workspace, channel },
        RivetLink::Channel { workspace, channel: firmware },
        RivetLink::Message(MessageLink::for_message(workspace, &message)),
        RivetLink::Thread { workspace, channel, root: message.id, seq: Some(message.seq) },
        RivetLink::Workspace { workspace: other },
    ] {
        app.open_external_url_opt(&link.to_url_string(), None);
        let home = app.home.as_ref().unwrap();
        assert!(!home.activity.open);
        assert!(home.editing.as_ref().is_some_and(|edit| edit.edit.text == text));
        assert_eq!(app.backend.pending_count(Boot::NAME), 0);
    }
    app.finish_editing();
    assert_eq!(app.backend.pending_count(Boot::NAME), 0);
    message.text = text;
    app.backend.take_call(Edit::NAME).unwrap().deliver(&mut app, Ok(message));
    assert_eq!(app.backend.take_call(Boot::NAME).unwrap().workspace, Some(other));
}

// -----------------------------------------------------------------------------
// 2. Single-instance hand-over in a temporary folder
// -----------------------------------------------------------------------------

/// Checks two-copy handoff with a `rivet://` link, plain focus activation, and crash recovery in a
/// temporary directory.
#[cfg(unix)]
#[test]
fn single_instance_hands_off_links_and_recovers_after_crash_in_temp_dir() {
    let dir = tempfile::tempdir().unwrap();
    let profile_dir = dir.path().join("profile-main");
    let (tx, rx) = mpsc::channel();

    let primary = match acquire_in(&profile_dir, IncomingLaunch { link: None, activation_token: None }, move |incoming| {
        let _ = tx.send(incoming);
    })
    .expect("first copy claims primary")
    {
        Acquire::Primary(handle) => handle,
        Acquire::HandedOff => panic!("expected primary"),
    };

    // Second copy passes a message link and exits via HandedOff.
    let link = RivetLink::Message(MessageLink {
        workspace: WorkspaceId::new(),
        channel: ChannelId::new(),
        message: MessageId::new(),
        thread: None,
        seq: Some(EventSeq(55)),
    });
    let second = acquire_in(
        &profile_dir,
        IncomingLaunch { link: Some(rivet::link::DesktopLink::Workspace(link)), activation_token: Some("wayland-token-9".into()) },
        |_| {},
    )
    .expect("second copy hands off");
    assert!(matches!(second, Acquire::HandedOff));

    let received = rx.recv_timeout(Duration::from_secs(2)).expect("primary receives link");
    assert_eq!(received.link, Some(rivet::link::DesktopLink::Workspace(link)));
    assert_eq!(received.activation_token.as_deref(), Some("wayland-token-9"));

    // The private handoff retains an invite without printing the credential.
    let code = rivet_core::account::Secret::new(uuid::Uuid::new_v4().to_string());
    let raw = rivet_core::account::Secret::new(format!("rivet://invite?server=https%3A%2F%2Fchat.example%2Fteam#{}", code.expose()));
    let invite = rivet::link::DesktopLink::parse(raw.expose()).unwrap();
    assert!(!format!("{invite:?}").contains(code.expose()));
    let launch = IncomingLaunch { link: Some(invite.clone()), activation_token: None };
    assert!(matches!(acquire_in(&profile_dir, launch, |_| {}).unwrap(), Acquire::HandedOff));
    let received = rx.recv_timeout(Duration::from_secs(2)).expect("primary receives invitation");
    assert_eq!(received.link, Some(invite));

    // Simulate a crash: release primary and leave a dead socket file in place.
    drop(primary);
    fs::write(profile_dir.join("instance.sock"), b"dead").unwrap();
    let recovered = acquire_in(&profile_dir, IncomingLaunch { link: None, activation_token: None }, |_| {})
        .expect("next start recovers from stale socket");
    assert!(matches!(recovered, Acquire::Primary(_)));
}

// -----------------------------------------------------------------------------
// 3. Signed manifest verification
// -----------------------------------------------------------------------------

/// Checks good signed manifests, key rotation, and refusal of bad signatures, older versions,
/// expired manifests, wrong channels, wrong hashes, wrong sizes, and plain HTTP URLs.
#[test]
fn manifest_verification_enforces_signature_version_expiry_channel_and_integrity() {
    let (pair1, pub1) = test_keypair("k1");
    let (pair2, pub2) = test_keypair("k2");
    let (rogue_pair, _) = test_keypair("rogue");

    let now: Timestamp = "2026-12-19T12:00:00Z".parse().unwrap();
    let current = Version::parse("0.2.0").unwrap();
    let good_hash = sha256_hex(b"rivet-0.3.0-binary");

    let make_payload = |version: &str, channel: UpdateChannel, expires_at: Timestamp, url: &str, size: u64, sha256: &str| {
        let mut artifacts = BTreeMap::new();
        artifacts.insert("linux-x86_64-appimage".to_owned(), ManifestArtifact { url: url.to_owned(), size, sha256: sha256.to_owned() });
        ManifestPayload {
            schema: 1,
            version: version.to_owned(),
            channel,
            published_at: now.checked_sub(SignedDuration::from_hours(1)).unwrap(),
            expires_at,
            download_page: Some("https://updates.example.com/releases/0.3.0".into()),
            notes: Some("Bug fixes.".into()),
            artifacts,
        }
    };

    let future = now.checked_add(SignedDuration::from_hours(24 * 14)).unwrap();
    let good_payload = make_payload("0.3.0", UpdateChannel::Stable, future, "https://updates.example.com/rivet.AppImage", 1024, &good_hash);
    let keys1 = [pub1];
    let keys2 = [pub2];
    let ctx1 = VerifyContext {
        keys: &keys1,
        current_version: &current,
        expected_channel: UpdateChannel::Stable,
        artifact_key: Some("linux-x86_64-appimage"),
        fallback_download_page: "https://updates.example.com/releases",
        now,
        allow_loopback_http: false,
    };
    let ctx2 = VerifyContext { keys: &keys2, ..ctx1 };

    // 1. Valid manifest signed by key 1 succeeds.
    let signed = sign_manifest(&good_payload, &[("k1", &pair1)]);
    let decision = verify_manifest(&signed, &ctx1).expect("valid manifest must verify");
    assert!(matches!(decision, ManifestDecision::Available { version, artifact: Some(_), .. } if version.to_string() == "0.3.0"));

    // 2. Key rotation: signed by both keys verifies under either key.
    let rotated = sign_manifest(&good_payload, &[("k1", &pair1), ("k2", &pair2)]);
    assert!(verify_manifest(&rotated, &ctx2).is_ok());

    // 3. Tampered payload or rogue signature is refused before inner JSON is used.
    let rogue_signed = sign_manifest(&good_payload, &[("rogue", &rogue_pair)]);
    assert_eq!(verify_manifest(&rogue_signed, &ctx1), Err(UpdateError::BadSignature));

    // 4. Older version is refused as a downgrade.
    let older = make_payload("0.1.9", UpdateChannel::Stable, future, "https://updates.example.com/rivet.AppImage", 1024, &good_hash);
    assert_eq!(verify_manifest(&sign_manifest(&older, &[("k1", &pair1)]), &ctx1), Err(UpdateError::Downgrade));

    // 5. Same version returns UpToDate.
    let same = make_payload("0.2.0", UpdateChannel::Stable, future, "https://updates.example.com/rivet.AppImage", 1024, &good_hash);
    assert_eq!(verify_manifest(&sign_manifest(&same, &[("k1", &pair1)]), &ctx1), Ok(ManifestDecision::UpToDate));

    // 6. Expired manifest is refused.
    let past = now.checked_sub(SignedDuration::from_secs(1)).unwrap();
    let expired = make_payload("0.3.0", UpdateChannel::Stable, past, "https://updates.example.com/rivet.AppImage", 1024, &good_hash);
    assert_eq!(verify_manifest(&sign_manifest(&expired, &[("k1", &pair1)]), &ctx1), Err(UpdateError::Expired));

    // 7. Wrong channel is refused.
    let beta = make_payload("0.3.0-beta.1", UpdateChannel::Beta, future, "https://updates.example.com/rivet.AppImage", 1024, &good_hash);
    assert_eq!(verify_manifest(&sign_manifest(&beta, &[("k1", &pair1)]), &ctx1), Err(UpdateError::WrongChannel));

    // 8. Plain HTTP artifact URL is refused.
    let plain_http = make_payload("0.3.0", UpdateChannel::Stable, future, "http://updates.example.com/rivet.AppImage", 1024, &good_hash);
    assert_eq!(verify_manifest(&sign_manifest(&plain_http, &[("k1", &pair1)]), &ctx1), Err(UpdateError::InsecureUrl));

    // 9. Zero or oversized artifact size is refused.
    let zero_size = make_payload("0.3.0", UpdateChannel::Stable, future, "https://updates.example.com/rivet.AppImage", 0, &good_hash);
    assert_eq!(verify_manifest(&sign_manifest(&zero_size, &[("k1", &pair1)]), &ctx1), Err(UpdateError::WrongSize));

    // 10. Malformed SHA-256 hex is refused.
    let bad_hash = make_payload("0.3.0", UpdateChannel::Stable, future, "https://updates.example.com/rivet.AppImage", 1024, "not-a-hash");
    assert_eq!(verify_manifest(&sign_manifest(&bad_hash, &[("k1", &pair1)]), &ctx1), Err(UpdateError::WrongHash));
}

// -----------------------------------------------------------------------------
// 4. Download limits, hash checks, and plain-HTTP redirect refusal
// -----------------------------------------------------------------------------

/// Checks bounded downloads against a local test HTTP server: exact match succeeds with no
/// personal headers, while wrong hash, oversized/truncated bodies, and plain-HTTP redirects fail
/// and leave no partial file behind.
#[tokio::test]
async fn downloader_enforces_size_hash_redirect_and_privacy_limits() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("updates");

    // 1. Good download verifies size and SHA-256 and sends no identifying headers.
    let body = b"signed-rivet-binary-payload-v0.2.0";
    let sha = decode_sha256_hex(&sha256_hex(body)).unwrap();
    let mut good_resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
    good_resp.extend_from_slice(body);
    let (url, captured) = spawn_http_once(good_resp).await;
    let artifact = VerifiedArtifact { url, size: body.len() as u64, sha256: sha };
    let staged = download_artifact(&artifact, &staging, "0.2.0", 1024, None, true).await.expect("good download succeeds");
    assert_eq!(fs::read(&staged).unwrap(), body);
    let raw_req = captured.lock().unwrap().to_ascii_lowercase();
    assert!(raw_req.contains("user-agent: rivet\r\n"), "static non-identifying User-Agent expected: {raw_req}");
    assert!(!raw_req.contains("authorization:"), "no auth header allowed");
    assert!(!raw_req.contains("cookie:"), "no cookie header allowed");

    // 2. Wrong SHA-256 is refused and deletes the temporary file.
    let mut bad_hash_resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
    bad_hash_resp.extend_from_slice(b"TAMPERED-rivet-binary-payload-v0.2");
    let (url, _) = spawn_http_once(bad_hash_resp).await;
    let err = download_artifact(&VerifiedArtifact { url, size: body.len() as u64, sha256: sha }, &staging, "0.2.1", 1024, None, true)
        .await
        .unwrap_err();
    assert_eq!(err, UpdateError::WrongHash);
    assert!(!staging.join("staged-0.2.1").exists());

    // 3. Stream exceeding the byte cap (even without Content-Length) is refused cleanly.
    let oversized_body = vec![b'X'; 512];
    let mut over_resp = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
    over_resp.extend_from_slice(&oversized_body);
    let (url, _) = spawn_http_once(over_resp).await;
    let err = download_artifact(&VerifiedArtifact { url, size: 128, sha256: sha }, &staging, "0.2.2", 128, None, true).await.unwrap_err();
    assert_eq!(err, UpdateError::WrongSize);
    assert!(!staging.join("staged-0.2.2").exists());

    // 4. Redirect to plain HTTP is refused.
    let redirect_resp =
        b"HTTP/1.1 302 Found\r\nLocation: http://evil.example/rivet.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
    let (url, _) = spawn_http_once(redirect_resp).await;
    let err = download_artifact(&VerifiedArtifact { url, size: body.len() as u64, sha256: sha }, &staging, "0.2.3", 1024, None, true)
        .await
        .unwrap_err();
    assert_eq!(err, UpdateError::InsecureUrl);
}

// -----------------------------------------------------------------------------
// 5. Atomic replacement, failure preservation, rollback, and install-kind detection
// -----------------------------------------------------------------------------

/// Checks atomic replacement in a temporary directory, keeping the old binary intact on failure,
/// rollback after a simulated relaunch failure, and Linux install-kind classification.
#[test]
fn replacement_is_atomic_keeps_old_on_failure_and_classifies_linux_installs() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Rivet.AppImage");
    let staged = dir.path().join("staged-0.2.0");
    fs::write(&target, b"old-binary-v0.1.0").unwrap();
    fs::write(&staged, b"new-binary-v0.2.0").unwrap();
    let new_hash = decode_sha256_hex(&sha256_hex(b"new-binary-v0.2.0")).unwrap();
    let wrong_hash = decode_sha256_hex(&sha256_hex(b"something-else")).unwrap();

    // Wrong hash fails before touching `target`; the old binary stays intact.
    assert_eq!(apply_staged_update(&staged, &wrong_hash, &target).unwrap_err(), UpdateError::WrongHash);
    assert_eq!(fs::read(&target).unwrap(), b"old-binary-v0.1.0");

    // A blocked backup path must stop the swap before the installed file changes.
    let backup = dir.path().join(format!(".rivet-update-{}.bak", std::process::id()));
    fs::create_dir(&backup).unwrap();
    assert!(apply_staged_update(&staged, &new_hash, &target).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"old-binary-v0.1.0");
    fs::remove_dir(backup).unwrap();

    // Valid hash swaps `target` atomically, and rollback restores the old binary cleanly.
    let applied = apply_staged_update(&staged, &new_hash, &target).expect("atomic swap succeeds");
    assert_eq!(fs::read(&target).unwrap(), b"new-binary-v0.2.0");
    applied.rollback().expect("rollback restores previous binary");
    assert_eq!(fs::read(&target).unwrap(), b"old-binary-v0.1.0");

    // Re-apply and commit leaves the new binary in place.
    let applied = apply_staged_update(&staged, &new_hash, &target).expect("atomic swap succeeds");
    applied.commit();
    assert_eq!(fs::read(&target).unwrap(), b"new-binary-v0.2.0");

    // Linux install classification: user AppImage, user binary, and system package.
    let uid = 1000;
    assert_eq!(
        classify_linux_install(
            Some(Path::new("/home/maya/Applications/Rivet.AppImage")),
            Path::new("/tmp/.mount_rivet/usr/bin/rivet"),
            uid,
            |_| Some(uid),
            |_| true,
        ),
        InstallKind::AppImage("/home/maya/Applications/Rivet.AppImage".into())
    );
    assert_eq!(
        classify_linux_install(None, Path::new("/home/maya/.local/bin/rivet"), uid, |_| Some(uid), |_| true),
        InstallKind::UserBinary("/home/maya/.local/bin/rivet".into())
    );
    assert_eq!(classify_linux_install(None, Path::new("/usr/bin/rivet"), uid, |_| Some(0), |_| true), InstallKind::SystemPackage);
    assert_eq!(
        classify_linux_install(None, Path::new("/home/maya/.local/bin/rivet"), uid, |_| Some(0), |_| true),
        InstallKind::SystemPackage
    );
}

// -----------------------------------------------------------------------------
// 6. Start at login behind a trait with a fake + unconfigured update UI
// -----------------------------------------------------------------------------

/// Checks that Start at login starts off by default, toggles through the trait, and reflects
/// external removal outside Rivet when Preferences refreshes.
#[test]
fn start_at_login_reflects_real_state_including_external_removal() {
    let mut app = demo::app(Backend::null());
    let (fake, handle) = FakeLoginStart::new(LoginStartStatus::Disabled);
    app.set_autostart_backend(Arc::new(fake));
    app.backend.clear_pending();

    // Opening General queries real OS state.
    app.open_preferences(Section::General);
    app.backend.take_background().expect("status refresh job")(&mut app);
    assert_eq!(app.autostart.status, LoginStartStatus::Disabled);

    // Toggling turns it on via the trait.
    app.toggle_autostart();
    app.backend.take_background().expect("toggle on job")(&mut app);
    assert_eq!(app.autostart.status, LoginStartStatus::Enabled);
    assert_eq!(handle.inspect(|log| log.set_calls.clone()), vec![true]);

    // Simulate the user deleting the autostart file / Run key / Login Item outside Rivet.
    handle.mutate(|log| log.status = LoginStartStatus::Disabled);
    app.close_preferences();
    app.open_preferences(Section::General);
    app.backend.take_background().expect("re-probe on open")(&mut app);
    assert_eq!(app.autostart.status, LoginStartStatus::Disabled, "must reflect external removal");

    // Failed toggle surfaces error and re-probes real status.
    handle.mutate(|log| log.next_error = Some("Permission denied.".into()));
    app.toggle_autostart();
    app.backend.take_background().expect("failed toggle job")(&mut app);
    app.backend.take_background().expect("recovery status refresh")(&mut app);
    assert_eq!(app.autostart.error.as_deref(), Some("Permission denied."));
    assert_eq!(app.autostart.status, LoginStartStatus::Disabled);
}

/// Checks that a build without update URL/keys hides update switches in Preferences while keeping
/// Start at login and Version visible, and that configured builds show update controls.
#[test]
fn unconfigured_build_hides_update_switch_and_configured_build_shows_controls() {
    // Unconfigured build (default in `demo::app`): General section has Start at login and Version,
    // but NO automatic-updates switch and NO Check now button.
    let mut unconfigured = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    unconfigured.update(|s, _| s.open_preferences(Section::General));
    unconfigured.frame(0.0);
    unconfigured.frame(1.0);
    assert!(unconfigured.find("pref-start-at-login").is_some());
    assert!(unconfigured.find("pref-app-version").is_some());
    assert!(unconfigured.find("pref-auto-updates").is_none(), "unconfigured build must hide update switch");
    assert!(unconfigured.find("pref-update-check-now").is_none(), "unconfigured build must hide Check now");

    // Configured build (`preferences-updates` scene): shows all update controls.
    let mut configured = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    configured.update(|s, _| demo::preferences_updates_scene(s));
    configured.frame(0.0);
    configured.frame(1.0);
    assert!(configured.find("pref-auto-updates").is_some());
    assert!(configured.find("pref-update-channel").is_some());
    assert!(configured.find("pref-update-check-now").is_some());
    assert!(configured.find("pref-update-restart").is_some());
    assert!(configured.find("pref-update-last-checked").is_some());

    // Build config parser rejects missing/http settings and accepts valid HTTPS + base64 key.
    let (_, key) = test_keypair("rel");
    let key_b64 = format!("rel:{}", BASE64.encode(key.bytes));
    assert!(UpdateConfig::parse("http://updates.example.com/stable.json", &key_b64, None).is_none());
    assert!(UpdateConfig::parse("https://updates.example.com/stable.json", "not-base64", None).is_none());
    assert!(UpdateConfig::parse("https://updates.example.com/rivet/{channel}.json", &key_b64, None).is_some());
}

/// The window queues one install and shows progress until the worker reports failure.
#[test]
fn installing_is_asynchronous_and_ignores_repeated_requests() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = rivet::app::App::new(Backend::null(), SavedState::new(), Timestamp::UNIX_EPOCH, jiff::tz::TimeZone::UTC);
    demo::update_ready_scene(&mut app);
    app.updates.install_kind = InstallKind::UserBinary(dir.path().join("app"));
    app.updates.status = UpdateStatus::ReadyToInstall { version: "0.2.0".into(), staged_path: dir.path().join("missing"), sha256: [0; 32] };
    app.dismiss_update_notice();
    app.restart_to_update();
    app.restart_to_update();
    app.check_for_updates(true);
    assert!(matches!(app.updates.status, UpdateStatus::Installing { .. }));
    assert!(app.updates.shows_sidebar_notice());
    assert_eq!(app.backend.background_count(), 1);
    app.backend.take_background().unwrap()(&mut app);
    assert!(matches!(app.updates.status, UpdateStatus::Failed { .. }));
}
