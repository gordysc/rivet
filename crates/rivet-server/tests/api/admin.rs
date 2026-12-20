//! Member administration, invites, guest access, workspace settings, and audit logs.

use std::time::Duration;

use jiff::SignedDuration;
use rivet_core::account::{Me, Secret, SignUp, VerifyEmail};
use rivet_core::admin::{
    Deactivate, DiscoverWorkspaces, ExportAuditCsv, JoinByDomain, LeaveWorkspace, ListAuditLog, ListInvites, Reactivate, RevokeInvite,
    SendInvite, SetGuestAccess, SetRole, TransferOwnership, UpdateWorkspaceSettings,
};
use rivet_core::channel::{Create as CreateChannel, Invite as InviteToChannel, Join as JoinChannel, MarkRead};
use rivet_core::event::ServerFrame;
use rivet_core::file::Delete as DeleteFile;
use rivet_core::member::{Update, UpdateProfile};
use rivet_core::message::{Edit as EditMessage, Post as PostMessage};
use rivet_core::saved::{List as ListSaved, Save as SaveMessage, SavedState};
use rivet_core::search::{Files as SearchFiles, Messages as SearchMessages, Quick as QuickSearch, Sort};
use rivet_core::thread::{Follow as FollowThread, Get as GetThread, List as ListThreads, MarkRead as MarkThreadRead};
use rivet_core::workspace::{AcceptInvite, Boot, Create as CreateWorkspace, CreateInvite, EditWindow, Role, WhoCan};
use rivet_core::{ErrorCode, Event, EventSeq};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::mail::Mailer;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{MailBox, PASSWORD, PATIENCE, Person, extract_code, serve, serve_with, wait_for_xact_lock_waiter};

/// Waits until two sessions in this test's database are blocked on a lock.
///
/// When two transactions contend on the same locked row, Postgres makes the first wait on the
/// holder's `transactionid` lock and the second wait on the row's `tuple` lock, so counting all
/// sessions with `wait_event_type = 'Lock'` observes both waiters.
async fn wait_for_two_waiters(db: &PgPool) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let waiting: i64 =
            sqlx::query_scalar("select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'")
                .fetch_one(db)
                .await
                .unwrap();
        if waiting >= 2 {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "expected two requests to wait on a lock, but {waiting} did");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Extracts an `rvi_...` invite token from a workspace invitation email.
fn extract_invite_code(email_text: &str) -> Secret {
    let line = email_text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("rvi_"))
        .unwrap_or_else(|| panic!("no invite code found in email:\n{email_text}"));
    Secret::new(line)
}

/// Minimal 1x1 PNG image bytes for testing workspace icons.
fn tiny_png() -> Vec<u8> {
    let mut bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0x20, 0x80, 0xE0, 0xFF]));
    img.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
    bytes
}

/// Verifies role changes, ownership transfer, last-owner protection, and cross-role/workspace refusals.
#[sqlx::test]
async fn member_roles_ownership_transfer_and_refusals(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&address, "Eve").await;
    let general = owner.channel("general").await;

    // Members and guests cannot perform any admin member actions.
    for caller in [&bob, &gus] {
        assert_eq!(
            caller.refused(SetRole { member: bob.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await,
            ErrorCode::Forbidden
        );
        assert_eq!(caller.refused(Deactivate { member: gus.member() }).await, ErrorCode::Forbidden);
        assert_eq!(caller.refused(Reactivate { member: gus.member(), guest_expires_at: None }).await, ErrorCode::Forbidden);
        assert_eq!(caller.refused(TransferOwnership { member: bob.member() }).await, ErrorCode::Forbidden);
        assert_eq!(
            caller.refused(SetGuestAccess { member: gus.member(), channels: Some(vec![general]), expires_at: Update::Keep }).await,
            ErrorCode::Forbidden
        );
    }

    // Admins cannot raise their own role, make owners, touch owners, or transfer ownership.
    assert_eq!(
        admin.refused(SetRole { member: admin.member(), role: Role::Owner, channels: vec![], guest_expires_at: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        admin.refused(SetRole { member: bob.member(), role: Role::Owner, channels: vec![], guest_expires_at: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        admin.refused(SetRole { member: owner.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(admin.refused(Deactivate { member: owner.member() }).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(TransferOwnership { member: bob.member() }).await, ErrorCode::Forbidden);

    // Another workspace's member answers NotFound.
    assert_eq!(
        owner.refused(SetRole { member: outsider.member(), role: Role::Member, channels: vec![], guest_expires_at: None }).await,
        ErrorCode::NotFound
    );
    assert_eq!(owner.refused(Deactivate { member: outsider.member() }).await, ErrorCode::NotFound);
    assert_eq!(owner.refused(Reactivate { member: outsider.member(), guest_expires_at: None }).await, ErrorCode::NotFound);
    assert_eq!(owner.refused(TransferOwnership { member: outsider.member() }).await, ErrorCode::NotFound);

    // Last owner cannot be demoted, deactivated, or leave.
    assert_eq!(
        owner.refused(SetRole { member: owner.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(owner.refused(Deactivate { member: owner.member() }).await, ErrorCode::Forbidden);
    assert_eq!(owner.refused(LeaveWorkspace {}).await, ErrorCode::Forbidden);

    // Owner promotes Bob -> Admin, then Admin demotes Bob -> Guest in #general, then promotes Gus -> Member.
    let promoted = owner.call(SetRole { member: bob.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(promoted.role, Role::Admin);

    let demoted =
        admin.call(SetRole { member: bob.member(), role: Role::Guest, channels: vec![general], guest_expires_at: None }).await.unwrap();
    assert_eq!(demoted.role, Role::Guest);
    assert_eq!(bob.boot().await.channels.iter().map(|c| c.channel.id).collect::<Vec<_>>(), [general]);

    let full_gus =
        admin.call(SetRole { member: gus.member(), role: Role::Member, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(full_gus.role, Role::Member);
    assert_eq!(gus.boot().await.channels.len(), 2, "promoted guest joins default channels");

    // Transfer ownership to Gus: Gus becomes Owner, Ada becomes Admin and can now leave.
    let new_owner = owner.call(TransferOwnership { member: gus.member() }).await.unwrap();
    assert_eq!(new_owner.role, Role::Owner);
    assert_eq!(owner.refused(TransferOwnership { member: admin.member() }).await, ErrorCode::Forbidden);
    owner.call(LeaveWorkspace {}).await.unwrap();
    assert_eq!(owner.refused(Boot {}).await, ErrorCode::Forbidden);
}

/// Verifies two owners acting at the same moment can never leave a workspace with zero owners.
#[sqlx::test]
async fn concurrent_owners_cannot_leave_workspace_without_owner(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Owner).await;
    let ws_id = ada.workspace.as_ref().unwrap().workspace.id;

    // Hold the workspace lock so both concurrent self-demotions contend on the same moment.
    let mut tx = db.begin().await.unwrap();
    let _: i64 = sqlx::query_scalar("select event_seq from workspaces where id = $1 for no key update")
        .bind(ws_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();

    let ada_clone = ada.clone();
    let bob_clone = bob.clone();
    let req_a = tokio::spawn(async move {
        ada_clone.call(SetRole { member: ada_clone.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await
    });
    let req_b = tokio::spawn(async move {
        bob_clone.call(SetRole { member: bob_clone.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await
    });

    wait_for_two_waiters(&db).await;
    tx.rollback().await.unwrap();

    let (res_a, res_b) = tokio::join!(req_a, req_b);
    let (res_a, res_b) = (res_a.unwrap(), res_b.unwrap());
    let successes = [res_a.is_ok(), res_b.is_ok()].into_iter().filter(|&ok| ok).count();
    let refusals = [res_a, res_b].into_iter().filter(|r| matches!(r, Err(e) if e.code == ErrorCode::Forbidden)).count();
    assert_eq!((successes, refusals), (1, 1), "exactly one owner demotion must succeed");

    let active_owners: i64 =
        sqlx::query_scalar("select count(*) from members where workspace_id = $1 and role = 'owner' and deactivated_at is null")
            .bind(ws_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(active_owners, 1);

    // Promote the demoted owner back and test mutual concurrent deactivation.
    let (survivor, former) = if ada.boot().await.members.iter().find(|m| m.id == ada.member()).unwrap().role == Role::Owner {
        (&ada, &bob)
    } else {
        (&bob, &ada)
    };
    survivor.call(SetRole { member: former.member(), role: Role::Owner, channels: vec![], guest_expires_at: None }).await.unwrap();

    let mut tx = db.begin().await.unwrap();
    let _: i64 = sqlx::query_scalar("select event_seq from workspaces where id = $1 for no key update")
        .bind(ws_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();

    let ada_clone = ada.clone();
    let bob_clone = bob.clone();
    let deact_a = tokio::spawn(async move { ada_clone.call(Deactivate { member: bob_clone.member() }).await });
    let ada_id = ada.member();
    let bob_clone2 = bob.clone();
    let deact_b = tokio::spawn(async move { bob_clone2.call(Deactivate { member: ada_id }).await });

    wait_for_two_waiters(&db).await;
    tx.rollback().await.unwrap();

    let (ra, rb) = tokio::join!(deact_a, deact_b);
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_eq!([ra.is_ok(), rb.is_ok()].into_iter().filter(|&ok| ok).count(), 1);
    assert_eq!([ra, rb].into_iter().filter(|r| matches!(r, Err(e) if e.code == ErrorCode::Forbidden)).count(), 1);

    let active_owners: i64 =
        sqlx::query_scalar("select count(*) from members where workspace_id = $1 and role = 'owner' and deactivated_at is null")
            .bind(ws_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(active_owners, 1);
}

/// Verifies deactivation immediately ends access and closes gateways in one workspace without
/// signing the account out of its other workspaces.
#[sqlx::test]
async fn deactivation_ends_access_immediately_only_in_that_workspace(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada_ws1 = Person::founder(&address, "Ada").await;
    let ws2_entry = ada_ws1.call(CreateWorkspace { name: "Beta".into(), org_id: None }).await.unwrap();
    let ada_ws2 = Person { workspace: Some(ws2_entry), ..ada_ws1.clone() };

    let bob_ws1 = ada_ws1.invite("Bob", Role::Member).await;
    let ws2_invite = ada_ws2.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    let bob_ws2_entry = bob_ws1.call(AcceptInvite { code: ws2_invite.code }).await.unwrap();
    let bob_ws2 = Person { workspace: Some(bob_ws2_entry), ..bob_ws1.clone() };

    let mut gw_ws1 = bob_ws1.listen().await;
    let mut gw_ws2 = bob_ws2.listen().await;

    // Deactivating Bob in Workspace 1 immediately closes his Workspace 1 gateway and blocks HTTP.
    let deactivated = ada_ws1.call(Deactivate { member: bob_ws1.member() }).await.unwrap();
    assert!(deactivated.deactivated);
    assert!(matches!(gw_ws1.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Forbidden));
    assert_eq!(bob_ws1.refused(Boot {}).await, ErrorCode::Forbidden);

    // His account session and Workspace 2 access + gateway remain completely unaffected.
    let me = bob_ws2.call(Me {}).await.unwrap();
    assert_eq!(me.workspaces.len(), 1);
    assert_eq!(me.workspaces[0].workspace.name, "Beta");
    let beta_general = ada_ws2.channel("general").await;
    let posted = ada_ws2.post(beta_general, "still connected here").await;
    assert_eq!(gw_ws2.message().await.id, posted.id);

    // Reactivating restores Workspace 1 access.
    let reactivated = ada_ws1.call(Reactivate { member: bob_ws1.member(), guest_expires_at: None }).await.unwrap();
    assert!(!reactivated.deactivated);
    assert_eq!(bob_ws1.boot().await.me, bob_ws1.member());
}

/// Verifies email invites, listing, revocation, public-domain refusal, and verified-domain joining.
#[sqlx::test]
async fn invites_email_list_revoke_and_verified_domain_join(db: PgPool) {
    let mailbox = MailBox::new();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let _ada_verify = mailbox.next_email().await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let _amy_verify = mailbox.next_email().await;

    // Invite Bob by email and verify the email delivers a single-use code.
    let sent = owner
        .call(SendInvite {
            email: "Bob@Acme.Example".into(),
            role: Role::Member,
            expires_in_days: 7,
            channels: vec![],
            guest_expires_at: None,
        })
        .await
        .unwrap();
    assert_eq!(sent.email.as_deref(), Some("bob@acme.example"));
    let invite_code = extract_invite_code(&mailbox.next_email().await);

    // Wrong email cannot accept an email-addressed invite.
    let eve = Person::sign_up(&address, "Eve").await;
    let _eve_verify = mailbox.next_email().await;
    assert_eq!(eve.refused(AcceptInvite { code: invite_code.clone() }).await, ErrorCode::Forbidden);

    // Bob signs up with matching email (different case) and accepts.
    let mut bob = Person::stranger(&address);
    let session = bob.call(SignUp { email: "BOB@acme.example".into(), name: "Bob".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    bob.token = Some(session.token);
    let _bob_verify = mailbox.next_email().await;
    bob.workspace = Some(bob.call(AcceptInvite { code: invite_code }).await.unwrap());
    assert_eq!(bob.boot().await.channels.len(), 2);

    // Listing and revoking invites require at least Admin; Admins cannot revoke Owner invites.
    assert_eq!(bob.refused(ListInvites::default()).await, ErrorCode::Forbidden);
    let owner_inv = owner.call(CreateInvite { role: Role::Owner, max_uses: Some(1), expires_in_days: 7 }).await.unwrap();
    assert_eq!(bob.refused(RevokeInvite { invite: owner_inv.id }).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(RevokeInvite { invite: owner_inv.id }).await, ErrorCode::Forbidden);

    let active_before = owner.call(ListInvites::default()).await.unwrap();
    assert!(active_before.invites.iter().any(|i| i.id == owner_inv.id));
    owner.call(RevokeInvite { invite: owner_inv.id }).await.unwrap();
    assert_eq!(eve.refused(AcceptInvite { code: owner_inv.code }).await, ErrorCode::NotFound);

    let active_after = owner.call(ListInvites::default()).await.unwrap();
    assert!(!active_after.invites.iter().any(|i| i.id == owner_inv.id));
    let all_invites = owner.call(ListInvites { after: None, include_inactive: true }).await.unwrap();
    assert!(all_invites.invites.iter().any(|i| i.id == owner_inv.id && i.revoked_at.is_some()));

    // Public mail domains are refused with a clear sentence.
    for public in ["gmail.com", "OUTLOOK.COM", "Proton.Me"] {
        let err =
            owner.call(UpdateWorkspaceSettings { allowed_domains: Some(vec![public.into()]), ..Default::default() }).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        assert!(err.message.contains("Public email domains"), "unexpected error: {err}");
    }

    // Configure an allowed company domain (case-insensitive).
    let ws =
        owner.call(UpdateWorkspaceSettings { allowed_domains: Some(vec!["Acme.Example".into()]), ..Default::default() }).await.unwrap();
    assert_eq!(ws.settings.allowed_domains, ["acme.example"]);

    // Unverified account at the allowed domain cannot discover or join.
    let mut carol = Person::stranger(&address);
    let carol_sess =
        carol.call(SignUp { email: "Carol@ACME.EXAMPLE".into(), name: "Carol".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    carol.token = Some(carol_sess.token);
    let carol_code = extract_code(&mailbox.next_email().await);
    assert!(carol.call(DiscoverWorkspaces {}).await.unwrap().workspaces.is_empty());
    assert_eq!(carol.refused(JoinByDomain { workspace: ws.id }).await, ErrorCode::Forbidden);

    // After verifying email, Carol discovers and joins Acme automatically.
    carol.call(VerifyEmail { code: Secret::new(carol_code) }).await.unwrap();
    let discovered = carol.call(DiscoverWorkspaces {}).await.unwrap().workspaces;
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].id, ws.id);
    let carol_entry = carol.call(JoinByDomain { workspace: ws.id }).await.unwrap();
    assert_eq!(carol_entry.role, Role::Member);

    // Verified account at a disallowed domain cannot discover or join.
    let mut dan = Person::stranger(&address);
    let dan_sess =
        dan.call(SignUp { email: "dan@other.example".into(), name: "Dan".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    dan.token = Some(dan_sess.token);
    let dan_code = extract_code(&mailbox.next_email().await);
    dan.call(VerifyEmail { code: Secret::new(dan_code) }).await.unwrap();
    assert!(dan.call(DiscoverWorkspaces {}).await.unwrap().workspaces.is_empty());
    assert_eq!(dan.refused(JoinByDomain { workspace: ws.id }).await, ErrorCode::NotFound);

    // Deactivating Carol prevents her from self-rejoining through the allowed domain.
    owner.call(Deactivate { member: carol_entry.member_id }).await.unwrap();
    assert_eq!(carol.refused(JoinByDomain { workspace: ws.id }).await, ErrorCode::Forbidden);
}

/// Verifies guest channel restrictions and request-time enforcement of guest end dates.
#[sqlx::test]
async fn guest_channels_and_expiry_enforced_per_request(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let _ada_mail = mailbox.next_email().await;
    let alpha = owner.call(CreateChannel { name: "alpha".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let beta = owner.call(CreateChannel { name: "beta".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let bob = owner.invite("Bob", Role::Member).await;
    let _bob_mail = mailbox.next_email().await;
    owner.call(InviteToChannel { channel: alpha, members: vec![bob.member()] }).await.unwrap();

    // Invite Gus by email as a Guest limited to #alpha with a 1-hour expiry.
    let expires = clock.now() + SignedDuration::from_hours(1);
    owner
        .call(SendInvite {
            email: "gus@partner.example".into(),
            role: Role::Guest,
            expires_in_days: 1,
            channels: vec![alpha],
            guest_expires_at: Some(expires),
        })
        .await
        .unwrap();
    let code = extract_invite_code(&mailbox.next_email().await);

    let mut gus = Person::stranger(&address);
    let sess = gus.call(SignUp { email: "gus@partner.example".into(), name: "Gus".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    gus.token = Some(sess.token);
    let _gus_mail = mailbox.next_email().await;
    gus.workspace = Some(gus.call(AcceptInvite { code }).await.unwrap());

    let boot = gus.boot().await;
    assert_eq!(boot.channels.iter().map(|c| c.channel.id).collect::<Vec<_>>(), [alpha]);
    assert!(boot.members.iter().any(|m| m.id == bob.member()));

    // Move Gus to #beta (where Bob is not a member) and extend expiry by another hour.
    let mut gus_gw = gus.listen().await;
    let extended = clock.now() + SignedDuration::from_hours(2);
    let updated =
        owner.call(SetGuestAccess { member: gus.member(), channels: Some(vec![beta]), expires_at: Update::Set(extended) }).await.unwrap();
    assert_eq!(updated.guest_expires_at.map(|t| t.as_second()), Some(extended.as_second()));

    let mut saw_left_alpha = false;
    let mut saw_joined_beta = false;
    let mut saw_removed_bob = false;
    for _ in 0..8 {
        if saw_left_alpha && saw_joined_beta && saw_removed_bob {
            break;
        }
        match gus_gw.event().await.1 {
            Event::ChannelLeft { channel } if channel == alpha => saw_left_alpha = true,
            Event::ChannelJoined { entry } if entry.channel.id == beta => saw_joined_beta = true,
            Event::MemberRemoved { member } if member == bob.member() => saw_removed_bob = true,
            _ => {}
        }
    }
    assert!(saw_left_alpha && saw_joined_beta && saw_removed_bob, "guest channel switch must update channels and peer visibility");

    // Advancing the clock past the guest end date immediately refuses requests without any sweep.
    clock.advance(Duration::from_secs(2 * 3600 + 5));
    assert_eq!(gus.refused(Boot {}).await, ErrorCode::Forbidden);
    assert!(gus.call(Me {}).await.unwrap().workspaces.is_empty());
    assert!(owner.boot().await.members.iter().find(|m| m.id == gus.member()).unwrap().deactivated);

    // Reactivating clears the expired end date and restores access.
    owner.call(Reactivate { member: gus.member(), guest_expires_at: None }).await.unwrap();
    assert_eq!(gus.boot().await.channels.iter().map(|c| c.channel.id).collect::<Vec<_>>(), [beta]);
}

/// Verifies workspace name, icon, channel/invite/mention policies, and message edit windows.
#[sqlx::test]
async fn workspace_settings_icon_and_enforcement(db: PgPool) {
    let clock = Clock::default();
    let options = AppOptions { clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&address, "Eve").await;
    let general = owner.channel("general").await;

    // Members and guests cannot change workspace settings.
    assert_eq!(bob.refused(UpdateWorkspaceSettings { name: Some("Hacked".into()), ..Default::default() }).await, ErrorCode::Forbidden);
    assert_eq!(gus.refused(UpdateWorkspaceSettings { name: Some("Hacked".into()), ..Default::default() }).await, ErrorCode::Forbidden);

    // Non-image uploads are rejected as workspace icon; a PNG upload works and is readable by guests.
    let txt = owner.upload("note.txt", b"hello".to_vec()).await;
    assert_eq!(owner.refused(UpdateWorkspaceSettings { icon_file: Update::Set(txt.id), ..Default::default() }).await, ErrorCode::Invalid);
    let png = owner.upload("logo.png", tiny_png()).await;
    let mut bob_gw = bob.listen().await;
    let updated = owner
        .call(UpdateWorkspaceSettings { name: Some("Acme Corp".into()), icon_file: Update::Set(png.id), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(updated.name, "Acme Corp");
    assert_eq!(updated.icon_file, Some(png.id));
    assert_eq!(bob_gw.event().await.1, Event::WorkspaceUpdated { workspace: updated });

    assert_eq!(gus.get_file(png.id, false, &[]).await.status(), 200);
    assert_eq!(outsider.get_file(png.id, false, &[]).await.status(), 404);
    assert_eq!(owner.refused(DeleteFile { file: png.id }).await, ErrorCode::Conflict);
    assert_eq!(
        owner
            .refused(PostMessage {
                channel: general,
                text: String::new(),
                thread: None,
                broadcast: false,
                nonce: Uuid::new_v4(),
                files: vec![png.id],
                kind: Default::default(),
                blocks: Vec::new()
            })
            .await,
        ErrorCode::Conflict
    );

    // Restrict channels, invites, and @channel/@here to Admins, then Owners.
    owner
        .call(UpdateWorkspaceSettings {
            create_channels: Some(WhoCan::Admins),
            invite_members: Some(WhoCan::Admins),
            mention_everyone: Some(WhoCan::Admins),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(bob.refused(CreateChannel { name: "nope".into(), purpose: String::new(), private: false }).await, ErrorCode::Forbidden);
    assert!(admin.call(CreateChannel { name: "ops".into(), purpose: String::new(), private: false }).await.is_ok());

    assert_eq!(bob.refused(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await, ErrorCode::Forbidden);
    assert!(admin.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.is_ok());

    assert_eq!(
        bob.refused(PostMessage {
            channel: general,
            text: "hey <!channel>".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new()
        })
        .await,
        ErrorCode::Forbidden
    );
    let bobs_msg = bob.post(general, "plain hello").await;
    assert_eq!(bob.refused(EditMessage { message: bobs_msg.id, text: "now <!here>".into(), blocks: None }).await, ErrorCode::Forbidden);
    assert!(admin.post(general, "admins can <!channel>").await.text.contains("<!channel>"));

    // Owner-only policies block Admins from acting AND from lowering the policy back.
    owner
        .call(UpdateWorkspaceSettings { create_channels: Some(WhoCan::Owners), invite_members: Some(WhoCan::Owners), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(admin.refused(CreateChannel { name: "denied".into(), purpose: String::new(), private: false }).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await, ErrorCode::Forbidden);
    assert_eq!(
        admin.refused(UpdateWorkspaceSettings { create_channels: Some(WhoCan::Members), ..Default::default() }).await,
        ErrorCode::Forbidden
    );

    // Only an owner opens or closes the workspace to agents on members' computers.
    let agents = |allowed| UpdateWorkspaceSettings { local_agents: Some(allowed), ..Default::default() };
    assert!(bob.boot().await.workspace.settings.local_agents);
    for caller in [&admin, &bob] {
        assert_eq!(caller.refused(agents(false)).await, ErrorCode::Forbidden);
    }
    assert!(!owner.call(agents(false)).await.unwrap().settings.local_agents);
    assert!(!bob.boot().await.workspace.settings.local_agents);
    assert_eq!(admin.refused(agents(true)).await, ErrorCode::Forbidden);
    // An admin can still send the value that is already set, next to another change.
    let same = UpdateWorkspaceSettings { name: Some("Quiet Works".into()), ..agents(false) };
    assert!(!admin.call(same).await.unwrap().settings.local_agents);
    let audit = owner.call(ListAuditLog::default()).await.unwrap().entries;
    assert!(audit.iter().any(|entry| entry.details["local_agents"] == serde_json::json!({"from":true,"to":false})));

    // Message edit window: timed limit, Never, and Always.
    owner.call(UpdateWorkspaceSettings { message_edit_window: Some(EditWindow::Seconds(60)), ..Default::default() }).await.unwrap();
    let timed = bob.post(general, "v1").await;
    clock.advance(Duration::from_secs(30));
    assert_eq!(bob.call(EditMessage { message: timed.id, text: "v2".into(), blocks: None }).await.unwrap().text, "v2");
    clock.advance(Duration::from_secs(31));
    assert_eq!(bob.refused(EditMessage { message: timed.id, text: "v3".into(), blocks: None }).await, ErrorCode::Forbidden);

    owner.call(UpdateWorkspaceSettings { message_edit_window: Some(EditWindow::Never), ..Default::default() }).await.unwrap();
    let fresh = bob.post(general, "immutable").await;
    assert_eq!(bob.refused(EditMessage { message: fresh.id, text: "changed".into(), blocks: None }).await, ErrorCode::Forbidden);

    owner.call(UpdateWorkspaceSettings { message_edit_window: Some(EditWindow::Always), ..Default::default() }).await.unwrap();
    assert_eq!(
        bob.call(EditMessage { message: fresh.id, text: "editable again".into(), blocks: None }).await.unwrap().text,
        "editable again"
    );
}

/// Verifies owner-only audit log paging, formula-safe CSV export, and absence of secrets.
#[sqlx::test]
async fn audit_log_paging_csv_injection_and_secret_safety(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&address, "Eve").await;

    // Give the owner a formula-triggering display name so CSV export exercises injection defense.
    owner.call(UpdateProfile { display_name: Some("=SUM(A1:A2)".into()), ..Default::default() }).await.unwrap();

    // Perform several audited actions and keep the secret invite code to assert it never leaks.
    let secret_invite = owner.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 5 }).await.unwrap();
    owner.call(RevokeInvite { invite: secret_invite.id }).await.unwrap();
    owner.call(SetRole { member: bob.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await.unwrap();
    owner.call(Deactivate { member: bob.member() }).await.unwrap();
    owner.call(Reactivate { member: bob.member(), guest_expires_at: None }).await.unwrap();
    owner.call(UpdateWorkspaceSettings { name: Some("+EvilCorp".into()), ..Default::default() }).await.unwrap();

    // Only owners may read or export the audit log.
    for caller in [&admin, &bob, &gus] {
        assert_eq!(caller.refused(ListAuditLog::default()).await, ErrorCode::Forbidden);
        assert_eq!(caller.refused(ExportAuditCsv::default()).await, ErrorCode::Forbidden);
    }

    // Another workspace's owner sees none of this workspace's entries.
    assert!(outsider.call(ListAuditLog::default()).await.unwrap().entries.is_empty());

    // Page newest first with a small limit and collect all entries without duplicates.
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let page = owner.call(ListAuditLog { after, limit: Some(3) }).await.unwrap();
        all.extend(page.entries);
        match page.next {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    assert!(all.len() >= 6);
    for pair in all.windows(2) {
        assert!(pair[0].id > pair[1].id, "audit log must be strictly newest first");
    }
    assert_eq!(all[0].action, "workspace.settings_updated");
    assert_eq!(all[1].action, "member.reactivated");
    assert_eq!(all[2].action, "member.deactivated");
    assert_eq!(all[3].action, "member.role_changed");
    assert_eq!(all[4].action, "invite.revoked");
    assert_eq!(all[5].action, "invite.created");

    // Secrets must never appear in audit details or CSV export.
    let secret_code = secret_invite.code.expose();
    for entry in &all {
        let serialized = serde_json::to_string(entry).unwrap();
        assert!(!serialized.contains(secret_code), "invite secret leaked into audit entry");
    }

    let exported = owner.call(ExportAuditCsv::default()).await.unwrap();
    assert!(!exported.csv.contains(secret_code), "invite secret leaked into audit CSV");
    assert!(exported.csv.starts_with("id,created_at,actor_id,actor_name,action,target_kind,target_id,details\r\n"));
    assert!(
        exported.csv.contains(",'=SUM(A1:A2),workspace.settings_updated,"),
        "formula-starting display name must be neutralized with leading quote:\n{}",
        exported.csv
    );
}

/// Verifies deactivated members and expired guests are refused by search and threads, omitted from
/// quick search, skipped by thread notifications, and that workspace icons never appear in `search.files`.
#[sqlx::test]
async fn deactivated_and_expired_guests_excluded_from_search_threads_and_icon_search(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let _ada_mail = mailbox.next_email().await;
    let alpha = owner.call(CreateChannel { name: "alpha".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let bob = owner.invite("Bob", Role::Member).await;
    let _bob_mail = mailbox.next_email().await;
    owner.call(InviteToChannel { channel: alpha, members: vec![bob.member()] }).await.unwrap();

    // Invite Gus as a guest in #alpha with a 1-hour expiry, plus a second guest Gill without expiry.
    let expires = clock.now() + SignedDuration::from_hours(1);
    owner
        .call(SendInvite {
            email: "gus@partner.example".into(),
            role: Role::Guest,
            expires_in_days: 1,
            channels: vec![alpha],
            guest_expires_at: Some(expires),
        })
        .await
        .unwrap();
    let gus_code = extract_invite_code(&mailbox.next_email().await);
    let mut gus = Person::stranger(&address);
    let sess = gus.call(SignUp { email: "gus@partner.example".into(), name: "Gus".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    gus.token = Some(sess.token);
    let _gus_mail = mailbox.next_email().await;
    gus.workspace = Some(gus.call(AcceptInvite { code: gus_code }).await.unwrap());

    let gill = owner.invite("Gill", Role::Guest).await;
    let _gill_mail = mailbox.next_email().await;
    owner.call(InviteToChannel { channel: alpha, members: vec![gill.member()] }).await.unwrap();

    // Post searchable content, share a file, and set an uploaded PNG as the workspace icon.
    let shared_file = owner.upload("nebula_spec.txt", b"spec".to_vec()).await;
    let root = owner
        .call(PostMessage {
            channel: alpha,
            text: "lantern nebula kickoff".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![shared_file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let icon = owner.upload("moonlit_emblem.png", tiny_png()).await;
    owner.call(UpdateWorkspaceSettings { icon_file: Update::Set(icon.id), ..Default::default() }).await.unwrap();

    // Workspace icon never appears in `search.files`, while the shared file does.
    let file_hits =
        owner.call(SearchFiles { query: "nebula".into(), sort: Sort::Newest, zone: None, after: None, limit: None }).await.unwrap().hits;
    assert_eq!(file_hits.len(), 1);
    assert_eq!(file_hits[0].file.id, shared_file.id);
    let icon_hits =
        owner.call(SearchFiles { query: "moonlit".into(), sort: Sort::Newest, zone: None, after: None, limit: None }).await.unwrap().hits;
    assert!(icon_hits.is_empty(), "workspace icon must not appear in search.files");

    // Gus posts a root message (so replies would auto-follow him) and a reply on `root`.
    let gus_root = gus.post(alpha, "gus question").await;
    let second_root = owner.post(alpha, "mention test").await;
    gus.call(PostMessage {
        channel: alpha,
        text: "gus reply".into(),
        thread: Some(root.id),
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![],
        kind: Default::default(),
        blocks: Vec::new(),
    })
    .await
    .unwrap();

    // Before deactivation/expiry, quick search includes both Bob and Gus (for regulars and shared guests).
    let quick_all = owner.call(QuickSearch { text: String::new(), limit: Some(20) }).await.unwrap().members;
    assert!(quick_all.iter().any(|m| m.id == bob.member()));
    assert!(quick_all.iter().any(|m| m.id == gus.member()));
    let gill_quick = gill.call(QuickSearch { text: "gu".into(), limit: Some(20) }).await.unwrap().members;
    assert!(gill_quick.iter().any(|m| m.id == gus.member()));

    // Deactivating Bob blocks him from every search and thread method and removes him from quick search.
    owner.call(Deactivate { member: bob.member() }).await.unwrap();
    assert_eq!(
        bob.refused(SearchMessages { query: "lantern".into(), sort: Sort::Newest, zone: None, after: None, limit: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        bob.refused(SearchFiles { query: "nebula".into(), sort: Sort::Newest, zone: None, after: None, limit: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(bob.refused(QuickSearch { text: "ada".into(), limit: None }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(ListThreads::default()).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(GetThread { channel: alpha, thread: root.id }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(FollowThread { channel: alpha, thread: root.id }).await, ErrorCode::Forbidden);

    let owner_quick_empty = owner.call(QuickSearch { text: String::new(), limit: Some(20) }).await.unwrap().members;
    assert!(!owner_quick_empty.iter().any(|m| m.id == bob.member()));
    let owner_quick_bob = owner.call(QuickSearch { text: "bo".into(), limit: Some(20) }).await.unwrap().members;
    assert!(!owner_quick_bob.iter().any(|m| m.id == bob.member()));

    // Advance the clock past Gus's guest expiry.
    let seq_before_expiry = gus.boot().await.seq;
    clock.advance(Duration::from_secs(3605));

    // Expired guest gets nothing from search or threads.
    assert_eq!(
        gus.refused(SearchMessages { query: "lantern".into(), sort: Sort::Newest, zone: None, after: None, limit: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        gus.refused(SearchFiles { query: "nebula".into(), sort: Sort::Newest, zone: None, after: None, limit: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(gus.refused(QuickSearch { text: "ada".into(), limit: None }).await, ErrorCode::Forbidden);
    assert_eq!(gus.refused(ListThreads::default()).await, ErrorCode::Forbidden);
    assert_eq!(gus.refused(GetThread { channel: alpha, thread: root.id }).await, ErrorCode::Forbidden);
    assert_eq!(gus.refused(FollowThread { channel: alpha, thread: root.id }).await, ErrorCode::Forbidden);
    assert_eq!(gus.refused(MarkThreadRead { channel: alpha, thread: root.id, seq: EventSeq(1) }).await, ErrorCode::Forbidden);

    // Quick search omits expired guest for both regular members and other guests (empty and prefix queries).
    for query in ["", "gu"] {
        let regular_people = owner.call(QuickSearch { text: query.into(), limit: Some(20) }).await.unwrap().members;
        assert!(!regular_people.iter().any(|m| m.id == gus.member()), "regular quick search({query:?}) must omit expired guest");
        let guest_people = gill.call(QuickSearch { text: query.into(), limit: Some(20) }).await.unwrap().members;
        assert!(!guest_people.iter().any(|m| m.id == gus.member()), "guest quick search({query:?}) must omit expired guest");
    }

    // While Gus is expired, replying to Gus's root and mentioning Gus in another thread must skip
    // thread notifications and mention auto-follow for him.
    owner
        .call(PostMessage {
            channel: alpha,
            text: "reply while expired".into(),
            thread: Some(gus_root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    owner
        .call(PostMessage {
            channel: alpha,
            text: format!("pinging <@{}> while expired", gus.member()),
            thread: Some(second_root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // Reactivate Gus and replay from `seq_before_expiry`: he must receive zero `ThreadUpdated`
    // events from the period he was expired, and must not have auto-followed `second_root`.
    owner.call(Reactivate { member: gus.member(), guest_expires_at: None }).await.unwrap();
    let mut replay = gus.connect(seq_before_expiry).await;
    loop {
        match replay.next().await {
            ServerFrame::Ready { .. } => break,
            ServerFrame::Event { event: Event::ThreadUpdated { thread, .. }, .. } => {
                panic!("expired guest must not receive ThreadUpdated for {thread}");
            }
            _ => {}
        }
    }
    let listed = gus.call(ListThreads::default()).await.unwrap();
    assert!(!listed.threads.iter().any(|t| t.root.id == second_root.id), "mentioning an expired guest must not auto-follow them");
}

/// Verifies guest channel updates (`members.setGuestAccess`) and Member<->Guest role changes
/// (`members.setRole`) hide and restore followed threads, `unread_threads`, and saved items.
#[sqlx::test]
async fn guest_channel_and_role_changes_sync_threads_unread_and_saved(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;
    let general = owner.channel("general").await;

    let alpha = owner.call(CreateChannel { name: "alpha".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let beta = owner.call(CreateChannel { name: "beta".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    // Bob joins #alpha but stays unjoined from public #beta; Gus starts only in #alpha.
    owner.call(InviteToChannel { channel: alpha, members: vec![bob.member()] }).await.unwrap();
    owner.call(SetGuestAccess { member: gus.member(), channels: Some(vec![alpha]), expires_at: Update::Keep }).await.unwrap();

    // Thread A in #alpha: followed and saved by both Bob and Gus, with 1 unread reply from Owner.
    let root_a = owner.post(alpha, "alpha thread").await;
    bob.call(PostMessage {
        channel: alpha,
        text: "bob in alpha".into(),
        thread: Some(root_a.id),
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![],
        kind: Default::default(),
        blocks: Vec::new(),
    })
    .await
    .unwrap();
    gus.call(PostMessage {
        channel: alpha,
        text: "gus in alpha".into(),
        thread: Some(root_a.id),
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![],
        kind: Default::default(),
        blocks: Vec::new(),
    })
    .await
    .unwrap();
    owner
        .call(PostMessage {
            channel: alpha,
            text: "owner follow-up in alpha".into(),
            thread: Some(root_a.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    gus.call(SaveMessage { message: root_a.id, due_at: None }).await.unwrap();

    // Thread B in unjoined public #beta: Bob follows and saves it, then Owner adds an unread reply.
    let root_b = owner.post(beta, "beta thread").await;
    owner
        .call(PostMessage {
            channel: beta,
            text: "first beta reply".into(),
            thread: Some(root_b.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    bob.call(FollowThread { channel: beta, thread: root_b.id }).await.unwrap();
    bob.call(SaveMessage { message: root_b.id, due_at: None }).await.unwrap();
    owner
        .call(PostMessage {
            channel: beta,
            text: "second beta reply".into(),
            thread: Some(root_b.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // Sanity check before changes: Gus has 1 unread thread (#alpha); Bob has 2 (#alpha + unjoined #beta).
    assert_eq!(gus.call(ListThreads::default()).await.unwrap().unread_threads, 1);
    assert_eq!(bob.call(ListThreads::default()).await.unwrap().unread_threads, 2);

    // 1. Move Gus from #alpha to #beta via `members.setGuestAccess`: hides #alpha thread, zeros unread_threads.
    let mut gus_gw = gus.listen().await;
    owner.call(SetGuestAccess { member: gus.member(), channels: Some(vec![beta]), expires_at: Update::Keep }).await.unwrap();

    let (mut saw_joined_beta, mut saw_left_alpha, mut saw_removed_bob) = (false, false, false);
    for _ in 0..8 {
        if saw_joined_beta && saw_left_alpha && saw_removed_bob {
            break;
        }
        match gus_gw.event().await.1 {
            Event::ChannelJoined { entry } if entry.channel.id == beta => saw_joined_beta = true,
            Event::ChannelLeft { channel } if channel == alpha => saw_left_alpha = true,
            Event::MemberRemoved { member } if member == bob.member() => saw_removed_bob = true,
            _ => {}
        }
    }
    assert!(saw_joined_beta && saw_left_alpha && saw_removed_bob);

    let gus_threads = gus.call(ListThreads::default()).await.unwrap();
    assert!(gus_threads.threads.is_empty());
    assert_eq!(gus_threads.unread_threads, 0);
    assert_eq!(gus.refused(GetThread { channel: alpha, thread: root_a.id }).await, ErrorCode::NotFound);
    assert!(gus.call(ListSaved { state: SavedState::InProgress, after: None, limit: 20 }).await.unwrap().items.is_empty());

    // Further replies in #alpha must produce zero gateway events for Gus.
    owner
        .call(PostMessage {
            channel: alpha,
            text: "hidden from gus".into(),
            thread: Some(root_a.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    gus_gw.assert_quiet().await;

    // 2. Re-add #alpha to Gus via `members.setGuestAccess`: `ChannelJoined` precedes `ThreadUpdated`
    // (same order as `channels.invite`) and restores `unread_threads`.
    owner.call(SetGuestAccess { member: gus.member(), channels: Some(vec![alpha, beta]), expires_at: Update::Keep }).await.unwrap();
    let mut joined_seq = None;
    let mut restored_seq = None;
    let mut channel_updated_seq = None;
    for _ in 0..8 {
        if joined_seq.is_some() && restored_seq.is_some() && channel_updated_seq.is_some() {
            break;
        }
        let (seq, event) = gus_gw.event().await;
        match event {
            Event::ChannelJoined { entry } if entry.channel.id == alpha => joined_seq = Some(seq),
            Event::ThreadUpdated { channel, thread, state, unread_threads } if channel == alpha && thread == root_a.id => {
                assert!(state.following && state.unread >= 2 && unread_threads == 1);
                restored_seq = Some(seq);
            }
            Event::ChannelUpdated { channel } if channel.id == alpha => channel_updated_seq = Some(seq),
            _ => {}
        }
    }
    assert!(
        joined_seq.unwrap() < restored_seq.unwrap() && restored_seq.unwrap() < channel_updated_seq.unwrap(),
        "ThreadUpdated must be logged after ChannelJoined and before ChannelUpdated"
    );
    assert_eq!(gus.call(ListThreads::default()).await.unwrap().unread_threads, 1);

    // 3. Demote Bob from Member to Guest limited to #general: forces gateway Reload, hides both
    // #alpha and unjoined public #beta threads/saved items, and zeroes `unread_threads`.
    let mut bob_gw = bob.listen().await;
    owner.call(SetRole { member: bob.member(), role: Role::Guest, channels: vec![general], guest_expires_at: None }).await.unwrap();
    let mut saw_reload = false;
    for _ in 0..6 {
        if matches!(bob_gw.next().await, ServerFrame::Reload) {
            saw_reload = true;
            break;
        }
    }
    assert!(saw_reload, "downgrading Member to Guest must trigger gateway Reload");

    let bob_boot = bob.boot().await;
    assert_eq!(bob_boot.unread_threads, 0);
    assert!(bob_boot.followed_threads.is_empty());
    assert!(bob.call(ListThreads::default()).await.unwrap().threads.is_empty());
    assert_eq!(bob.refused(GetThread { channel: beta, thread: root_b.id }).await, ErrorCode::NotFound);
    assert!(bob.call(ListSaved { state: SavedState::InProgress, after: None, limit: 20 }).await.unwrap().items.is_empty());

    // After reconnecting as a Guest, replies in unjoined public #beta and removed #alpha must be silent.
    let mut bob_gw2 = bob.listen().await;
    owner
        .call(PostMessage {
            channel: beta,
            text: "unjoined public reply".into(),
            thread: Some(root_b.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    owner
        .call(PostMessage {
            channel: alpha,
            text: "removed channel reply".into(),
            thread: Some(root_a.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    bob_gw2.assert_quiet().await;

    // 4. Promoting Bob back to Member triggers Reload and restores public-channel threads and saved items.
    owner.call(SetRole { member: bob.member(), role: Role::Member, channels: vec![], guest_expires_at: None }).await.unwrap();
    let mut saw_reload_up = false;
    for _ in 0..6 {
        if matches!(bob_gw2.next().await, ServerFrame::Reload) {
            saw_reload_up = true;
            break;
        }
    }
    assert!(saw_reload_up, "promoting Guest to Member must trigger gateway Reload");

    let bob_boot_up = bob.boot().await;
    assert_eq!(bob_boot_up.unread_threads, 2);
    assert_eq!(bob_boot_up.followed_threads.len(), 2);
    let bob_saved = bob.call(ListSaved { state: SavedState::InProgress, after: None, limit: 20 }).await.unwrap().items;
    assert!(bob_saved.iter().any(|item| item.message.id == root_b.id));
}

/// Verifies re-entry rules for deactivated members, expired guests, and voluntary departures
/// across link invites, email invites (made before vs after), and domain join, plus `member.left`
/// and `member.joined` audit rows.
#[sqlx::test]
async fn reentry_rules_for_deactivated_expired_and_departed_members(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let _ada_mail = mailbox.next_email().await;
    let ws =
        owner.call(UpdateWorkspaceSettings { allowed_domains: Some(vec!["acme.example".into()]), ..Default::default() }).await.unwrap();

    // Helper: sign up and verify an `@acme.example` account.
    let verified_account = |name: &str, email: &str| {
        let address = address.clone();
        let name = name.to_owned();
        let email = email.to_owned();
        let mailbox = &mailbox;
        async move {
            let mut person = Person::stranger(&address);
            let sess = person.call(SignUp { email, name, password: Secret::new(PASSWORD) }).await.unwrap();
            person.token = Some(sess.token);
            let code = extract_code(&mailbox.next_email().await);
            person.call(VerifyEmail { code: Secret::new(code) }).await.unwrap();
            person
        }
    };

    // 1. Deactivated member: blocked from link invite (without burning its use), domain join, and
    //    email invite created before deactivation; allowed back via email invite created after.
    let mut bob = verified_account("Bob", "bob@acme.example").await;
    let bob_entry = bob.call(JoinByDomain { workspace: ws.id }).await.unwrap();
    bob.workspace = Some(bob_entry);

    let pre_deact_email = owner
        .call(SendInvite {
            email: "bob@acme.example".into(),
            role: Role::Member,
            expires_in_days: 7,
            channels: vec![],
            guest_expires_at: None,
        })
        .await
        .unwrap();
    let pre_deact_code = extract_invite_code(&mailbox.next_email().await);
    let one_use_link = owner.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 7 }).await.unwrap();

    clock.advance(Duration::from_secs(2));
    owner.call(Deactivate { member: bob.member() }).await.unwrap();

    let expected_msg = "Your access to this workspace has ended. Ask an admin to reactivate you.";
    let link_err = bob.call(AcceptInvite { code: one_use_link.code.clone() }).await.unwrap_err();
    assert_eq!((link_err.code, link_err.message.as_str()), (ErrorCode::Forbidden, expected_msg));
    let domain_err = bob.call(JoinByDomain { workspace: ws.id }).await.unwrap_err();
    assert_eq!((domain_err.code, domain_err.message.as_str()), (ErrorCode::Forbidden, expected_msg));
    assert!(bob.call(DiscoverWorkspaces {}).await.unwrap().workspaces.is_empty());
    let old_email_err = bob.call(AcceptInvite { code: pre_deact_code }).await.unwrap_err();
    assert_eq!((old_email_err.code, old_email_err.message.as_str()), (ErrorCode::Forbidden, expected_msg));

    // Refused link attempt did not increment `uses`: a fresh account can still use the 1-use link.
    let newcomer = Person::sign_up(&address, "Newcomer").await;
    let _new_mail = mailbox.next_email().await;
    assert!(newcomer.call(AcceptInvite { code: one_use_link.code.clone() }).await.is_ok());

    // An ordinary member may invite people, but can't undo what an admin decided.
    clock.advance(Duration::from_secs(2));
    let mut dora = verified_account("Dora", "dora@acme.example").await;
    dora.workspace = Some(dora.call(JoinByDomain { workspace: ws.id }).await.unwrap());
    dora.call(SendInvite {
        email: "bob@acme.example".into(),
        role: Role::Member,
        expires_in_days: 7,
        channels: vec![],
        guest_expires_at: None,
    })
    .await
    .unwrap();
    let member_code = extract_invite_code(&mailbox.next_email().await);
    let member_err = bob.call(AcceptInvite { code: member_code.clone() }).await.unwrap_err();
    assert_eq!((member_err.code, member_err.message.as_str()), (ErrorCode::Forbidden, expected_msg));

    // An owner's email invite created after deactivation lets Bob return.
    clock.advance(Duration::from_secs(2));
    let post_deact_email = owner
        .call(SendInvite {
            email: "bob@acme.example".into(),
            role: Role::Member,
            expires_in_days: 7,
            channels: vec![],
            guest_expires_at: None,
        })
        .await
        .unwrap();
    let post_deact_code = extract_invite_code(&mailbox.next_email().await);
    let bob_back = bob.call(AcceptInvite { code: post_deact_code.clone() }).await.unwrap();
    assert_eq!(bob_back.role, Role::Member);

    // 2. Expired guest: same rules — link, domain, and pre-expiry email fail; post-expiry email works.
    let mut gus = verified_account("Gus", "gus@acme.example").await;
    let gus_expires = clock.now() + SignedDuration::from_hours(1);
    owner
        .call(SendInvite {
            email: "gus@acme.example".into(),
            role: Role::Guest,
            expires_in_days: 7,
            channels: vec![],
            guest_expires_at: Some(gus_expires),
        })
        .await
        .unwrap();
    let gus_join_code = extract_invite_code(&mailbox.next_email().await);
    gus.workspace = Some(gus.call(AcceptInvite { code: gus_join_code }).await.unwrap());

    clock.advance(Duration::from_secs(600));
    owner
        .call(SendInvite {
            email: "gus@acme.example".into(),
            role: Role::Member,
            expires_in_days: 7,
            channels: vec![],
            guest_expires_at: None,
        })
        .await
        .unwrap();
    let pre_exp_code = extract_invite_code(&mailbox.next_email().await);
    let gus_link = owner.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 7 }).await.unwrap();

    clock.advance(Duration::from_secs(3100));
    let err = gus.call(AcceptInvite { code: gus_link.code.clone() }).await.unwrap_err();
    assert_eq!((err.code, err.message.as_str()), (ErrorCode::Forbidden, expected_msg));
    let err = gus.call(JoinByDomain { workspace: ws.id }).await.unwrap_err();
    assert_eq!((err.code, err.message.as_str()), (ErrorCode::Forbidden, expected_msg));
    let err = gus.call(AcceptInvite { code: pre_exp_code }).await.unwrap_err();
    assert_eq!((err.code, err.message.as_str()), (ErrorCode::Forbidden, expected_msg));

    // Refused link attempt kept `uses == 0`.
    let listed = owner.call(ListInvites::default()).await.unwrap().invites;
    assert_eq!(listed.iter().find(|i| i.id == gus_link.id).unwrap().uses, 0);

    clock.advance(Duration::from_secs(2));
    owner
        .call(SendInvite {
            email: "gus@acme.example".into(),
            role: Role::Member,
            expires_in_days: 7,
            channels: vec![],
            guest_expires_at: None,
        })
        .await
        .unwrap();
    let post_exp_code = extract_invite_code(&mailbox.next_email().await);
    assert_eq!(gus.call(AcceptInvite { code: post_exp_code }).await.unwrap().role, Role::Member);

    // 3. Voluntary departure (`members.leave`): may return via non-owner link or domain, never
    //    regains a higher role or Owner via a link.
    let mut carol = verified_account("Carol", "carol@acme.example").await;
    carol.workspace = Some(carol.call(JoinByDomain { workspace: ws.id }).await.unwrap());
    owner.call(SetRole { member: carol.member(), role: Role::Owner, channels: vec![], guest_expires_at: None }).await.unwrap();
    carol.call(LeaveWorkspace {}).await.unwrap();

    let owner_link = owner.call(CreateInvite { role: Role::Owner, max_uses: Some(1), expires_in_days: 7 }).await.unwrap();
    assert_eq!(carol.refused(AcceptInvite { code: owner_link.code }).await, ErrorCode::Forbidden);
    let listed = owner.call(ListInvites::default()).await.unwrap().invites;
    assert_eq!(listed.iter().find(|i| i.id == owner_link.id).unwrap().uses, 0);

    // Carol rediscovers and rejoins via domain as Member (not Owner).
    let discovered = carol.call(DiscoverWorkspaces {}).await.unwrap().workspaces;
    assert!(discovered.iter().any(|w| w.id == ws.id));
    let carol_domain_back = carol.call(JoinByDomain { workspace: ws.id }).await.unwrap();
    assert_eq!(carol_domain_back.role, Role::Member);

    // Carol leaves again and rejoins via a Member link invite.
    carol.call(LeaveWorkspace {}).await.unwrap();
    let member_link = owner.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 7 }).await.unwrap();
    let carol_link_back = carol.call(AcceptInvite { code: member_link.code.clone() }).await.unwrap();
    assert_eq!(carol_link_back.role, Role::Member);

    // 4. Audit log records `member.left` and `member.joined` with `via` and `invite_id`, never codes.
    let audit = owner.call(ListAuditLog { after: None, limit: Some(100) }).await.unwrap().entries;
    assert!(audit.iter().any(|e| e.action == "member.left" && e.target_id == Some(carol.member().0)));
    assert!(audit.iter().any(|e| e.action == "member.joined"
        && e.details["via"] == "email_invite"
        && e.details["invite_id"] == serde_json::json!(post_deact_email.id)));
    assert!(audit.iter().any(|e| e.action == "member.joined"
        && e.details["via"] == "link_invite"
        && e.details["invite_id"] == serde_json::json!(member_link.id)));
    assert!(audit.iter().any(|e| e.action == "member.joined" && e.details["via"] == "domain" && e.details["domain"] == "acme.example"));
    assert!(!audit.iter().any(|e| e.action == "member.joined" && e.details["invite_id"] == serde_json::json!(pre_deact_email.id)));

    let audit_json = serde_json::to_string(&audit).unwrap();
    for secret in [one_use_link.code.expose(), member_code.expose(), post_deact_code.expose(), member_link.code.expose()] {
        assert!(!audit_json.contains(secret), "invite secret leaked into audit log");
    }
}

/// Verifies open invites made by a deactivated, departed, or demoted member are revoked in the
/// same change with one counted audit row, and policy/maker checks run at accept time.
#[sqlx::test]
async fn invites_revoked_on_deactivation_leave_and_demotion_and_checked_at_accept(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let amy = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let carol = owner.invite("Carol", Role::Admin).await;
    let dan = owner.invite("Dan", Role::Member).await;
    let owner2 = owner.invite("Owen", Role::Owner).await;
    let stranger = Person::sign_up(&address, "Stranger").await;

    // 1. Deactivating Amy revokes both of her open links with one `invites.revoked` audit row.
    let amy_link1 = amy.call(CreateInvite { role: Role::Member, max_uses: Some(5), expires_in_days: 7 }).await.unwrap();
    let amy_link2 = amy.call(CreateInvite { role: Role::Admin, max_uses: Some(5), expires_in_days: 7 }).await.unwrap();
    owner.call(Deactivate { member: amy.member() }).await.unwrap();
    assert_eq!(stranger.refused(AcceptInvite { code: amy_link1.code }).await, ErrorCode::NotFound);
    assert_eq!(stranger.refused(AcceptInvite { code: amy_link2.code }).await, ErrorCode::NotFound);

    let audit = owner.call(ListAuditLog { after: None, limit: Some(20) }).await.unwrap().entries;
    let amy_revoked =
        audit.iter().find(|e| e.action == "invites.revoked" && e.target_id == Some(amy.member().0)).expect("expected invites.revoked");
    assert_eq!(amy_revoked.details["count"], 2);
    assert_eq!(amy_revoked.details["reason"], "deactivated");

    // 2. Voluntary leave revokes Bob's open link and logs `member.left` + `invites.revoked`.
    let bob_link = bob.call(CreateInvite { role: Role::Member, max_uses: Some(5), expires_in_days: 7 }).await.unwrap();
    bob.call(LeaveWorkspace {}).await.unwrap();
    assert_eq!(stranger.refused(AcceptInvite { code: bob_link.code }).await, ErrorCode::NotFound);
    let audit = owner.call(ListAuditLog { after: None, limit: Some(20) }).await.unwrap().entries;
    assert!(audit.iter().any(|e| e.action == "member.left" && e.target_id == Some(bob.member().0)));
    let bob_revoked = audit.iter().find(|e| e.action == "invites.revoked" && e.target_id == Some(bob.member().0)).unwrap();
    assert_eq!(bob_revoked.details["count"], 1);
    assert_eq!(bob_revoked.details["reason"], "left");

    // 3. Demoting Carol from Admin -> Member revokes her Admin invite (keeping Member invite);
    //    demoting her further to Guest revokes her remaining Member invite.
    let carol_admin_link = carol.call(CreateInvite { role: Role::Admin, max_uses: Some(5), expires_in_days: 7 }).await.unwrap();
    let carol_member_link = carol.call(CreateInvite { role: Role::Member, max_uses: Some(5), expires_in_days: 7 }).await.unwrap();
    owner.call(SetRole { member: carol.member(), role: Role::Member, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(stranger.refused(AcceptInvite { code: carol_admin_link.code }).await, ErrorCode::NotFound);
    let active_ids: Vec<_> = owner.call(ListInvites::default()).await.unwrap().invites.into_iter().map(|i| i.id).collect();
    assert!(active_ids.contains(&carol_member_link.id), "member-level link stays open while Member can still invite");

    owner.call(SetRole { member: carol.member(), role: Role::Guest, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(stranger.refused(AcceptInvite { code: carol_member_link.code }).await, ErrorCode::NotFound);
    let audit = owner.call(ListAuditLog { after: None, limit: Some(20) }).await.unwrap().entries;
    let carol_revocations: Vec<_> =
        audit.iter().filter(|e| e.action == "invites.revoked" && e.target_id == Some(carol.member().0)).collect();
    assert_eq!(carol_revocations.len(), 2);
    assert!(carol_revocations.iter().all(|e| e.details["count"] == 1 && e.details["reason"] == "role_changed"));

    // 4. Transferring ownership steps Owen down to Admin and revokes his open Owner invite.
    let owen_owner_link = owner2.call(CreateInvite { role: Role::Owner, max_uses: Some(1), expires_in_days: 7 }).await.unwrap();
    owner2.call(TransferOwnership { member: dan.member() }).await.unwrap();
    assert_eq!(stranger.refused(AcceptInvite { code: owen_owner_link.code }).await, ErrorCode::NotFound);

    // 5. Tightening `invite_members` policy blocks existing links made by roles below the new policy at accept time.
    let frank = owner.invite("Frank", Role::Member).await;
    let frank_link = frank.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 7 }).await.unwrap();
    owner.call(UpdateWorkspaceSettings { invite_members: Some(WhoCan::Admins), ..Default::default() }).await.unwrap();
    assert_eq!(stranger.refused(AcceptInvite { code: frank_link.code }).await, ErrorCode::NotFound);
}

/// Verifies `members.setGuestAccess` leaves a guest in private channels the caller cannot see,
/// while demoting a full member to guest removes all unchosen channels.
#[sqlx::test]
async fn set_guest_access_preserves_hidden_private_channels_while_demotion_removes_them(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;

    let alpha = owner.call(CreateChannel { name: "alpha".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let beta = owner.call(CreateChannel { name: "beta".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    // Private channel that Owner, Bob, and Gus belong to, but Admin Amy cannot see.
    let secret = owner.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    owner.call(InviteToChannel { channel: alpha, members: vec![bob.member(), gus.member()] }).await.unwrap();
    owner.call(InviteToChannel { channel: secret, members: vec![bob.member(), gus.member()] }).await.unwrap();

    // Amy cannot see #secret, so replacing Gus's channels with [#beta] swaps #alpha -> #beta and
    // keeps Gus in #secret.
    admin.call(SetGuestAccess { member: gus.member(), channels: Some(vec![beta]), expires_at: Update::Keep }).await.unwrap();
    let gus_channels: Vec<_> = gus.boot().await.channels.into_iter().map(|c| c.channel.id).collect();
    assert!(gus_channels.contains(&beta));
    assert!(gus_channels.contains(&secret), "setGuestAccess must preserve private channels the caller cannot see");
    assert!(!gus_channels.contains(&alpha));
    assert_eq!(gus.post(secret, "still in secret").await.channel, secret);

    // Demoting full member Bob to Guest with channels: [#beta] removes ALL unchosen channels,
    // including #general, #alpha, and #secret.
    admin.call(SetRole { member: bob.member(), role: Role::Guest, channels: vec![beta], guest_expires_at: None }).await.unwrap();
    let bob_channels: Vec<_> = bob.boot().await.channels.into_iter().map(|c| c.channel.id).collect();
    assert_eq!(bob_channels, [beta]);
}

/// Verifies an open guest gateway stops delivering the moment `guest_expires_at` passes (without
/// waiting for the 30-second session check), and picks up extended, cleared, or role-changed
/// deadlines live across servers through the bus.
#[sqlx::test]
async fn guest_gateway_stops_at_expiry_and_updates_deadline_across_servers(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let bus = Bus::local();
    let options_a = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), clock: clock.clone(), ..AppOptions::default() };
    let options_b = AppOptions { clock: clock.clone(), ..AppOptions::default() };
    let server_a = serve_with(db.clone(), bus.clone(), options_a).await;
    let server_b = serve_with(db, bus, options_b).await;

    let owner = Person::founder(&server_a, "Ada").await;
    let _ada_mail = mailbox.next_email().await;
    let alpha = owner.call(CreateChannel { name: "alpha".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let initial_expiry = clock.now() + SignedDuration::from_hours(1);
    owner
        .call(SendInvite {
            email: "gus@partner.example".into(),
            role: Role::Guest,
            expires_in_days: 7,
            channels: vec![alpha],
            guest_expires_at: Some(initial_expiry),
        })
        .await
        .unwrap();
    let gus_code = extract_invite_code(&mailbox.next_email().await);
    let mut gus = Person::stranger(&server_a);
    let sess = gus.call(SignUp { email: "gus@partner.example".into(), name: "Gus".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    gus.token = Some(sess.token);
    let _gus_mail = mailbox.next_email().await;
    gus.workspace = Some(gus.call(AcceptInvite { code: gus_code }).await.unwrap());

    let mut gus_gw = gus.listen().await;
    let owner_b = owner.at(&server_b);

    // Extending the deadline on server B updates the open connection on server A without a reload.
    let extended = clock.now() + SignedDuration::from_hours(3);
    owner_b.call(SetGuestAccess { member: gus.member(), channels: None, expires_at: Update::Set(extended) }).await.unwrap();
    loop {
        if let (_, Event::MemberUpdated { member }) = gus_gw.event().await
            && member.id == gus.member()
            && member.guest_expires_at.is_some()
        {
            break;
        }
    }

    // Passing the old 1-hour deadline keeps the connection alive because the new deadline is 3 hours.
    clock.advance(Duration::from_secs(2 * 3600));
    owner_b.post(alpha, "still welcome").await;
    assert_eq!(gus_gw.message().await.text, "still welcome");

    // Passing the new deadline stops delivery at once and closes the socket (no 30-second wait).
    clock.advance(Duration::from_secs(2 * 3600));
    owner_b.post(alpha, "after expiry").await;
    match gus_gw.next().await {
        ServerFrame::Closing { error } => assert_eq!(error.code, ErrorCode::Forbidden),
        other => panic!("expected Closing right after guest expiry, got {other:?}"),
    }

    // Clearing the deadline on server B keeps the open connection on server A alive past the old time.
    let second_expiry = clock.now() + SignedDuration::from_hours(1);
    owner_b.call(Reactivate { member: gus.member(), guest_expires_at: Some(second_expiry) }).await.unwrap();
    let mut gus_gw = gus.listen().await;
    owner_b.call(SetGuestAccess { member: gus.member(), channels: None, expires_at: Update::Clear }).await.unwrap();
    loop {
        if let (_, Event::MemberUpdated { member }) = gus_gw.event().await
            && member.id == gus.member()
            && member.guest_expires_at.is_none()
        {
            break;
        }
    }
    clock.advance(Duration::from_secs(2 * 3600));
    owner_b.post(alpha, "no deadline now").await;
    assert_eq!(gus_gw.message().await.text, "no deadline now");

    // Changing the role from Guest to Member on server B asks the open gateway on server A to reload.
    owner_b.call(SetRole { member: gus.member(), role: Role::Member, channels: vec![], guest_expires_at: None }).await.unwrap();
    loop {
        match gus_gw.next().await {
            ServerFrame::Reload => break,
            ServerFrame::Event { .. } | ServerFrame::Signal { .. } => {}
            other => panic!("expected Reload after guest promotion, got {other:?}"),
        }
    }
}

/// Verifies a write waiting on the workspace lock re-reads the caller's role and active status
/// inside `Change::begin` instead of trusting the pre-lock `Actor`.
#[sqlx::test]
async fn waiting_write_uses_fresh_role_after_workspace_lock(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let ws_id = owner.workspace.as_ref().unwrap().workspace.id;
    let general = owner.channel("general").await;
    let public_room =
        owner.call(CreateChannel { name: "public-room".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    // 1. Bob starts `channels.join` as a full Member, blocks on the workspace lock, and is
    //    demoted to Guest before the lock is released; `join` must refuse using the fresh role.
    let mut tx = db.begin().await.unwrap();
    let _: i64 = sqlx::query_scalar("select event_seq from workspaces where id = $1 for no key update")
        .bind(ws_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let xid: String = sqlx::query_scalar("select txid_current()::text").fetch_one(&mut *tx).await.unwrap();

    let join_fut = bob.call(JoinChannel { channel: public_room });
    tokio::pin!(join_fut);
    tokio::select! {
        res = &mut join_fut => panic!("channels.join must wait on the workspace lock, got {res:?}"),
        () = wait_for_xact_lock_waiter(&db, &xid) => {}
    }

    sqlx::query("update members set role = 'guest' where id = $1").bind(bob.member()).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    let join_err = join_fut.await.unwrap_err();
    assert_eq!(join_err.code, ErrorCode::NotFound);
    assert!(!bob.boot().await.channels.iter().any(|c| c.channel.id == public_room));

    // 2. Bob starts `channels.markRead` while active, blocks on the workspace lock, and is
    //    deactivated before the lock is released; the waiting write must be rejected.
    let mut tx = db.begin().await.unwrap();
    let _: i64 = sqlx::query_scalar("select event_seq from workspaces where id = $1 for no key update")
        .bind(ws_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let xid: String = sqlx::query_scalar("select txid_current()::text").fetch_one(&mut *tx).await.unwrap();

    let mark_fut = bob.call(MarkRead { channel: general, seq: EventSeq::ZERO });
    tokio::pin!(mark_fut);
    tokio::select! {
        res = &mut mark_fut => panic!("channels.markRead must wait on the workspace lock, got {res:?}"),
        () = wait_for_xact_lock_waiter(&db, &xid) => {}
    }

    sqlx::query("update members set deactivated_at = now() where id = $1").bind(bob.member()).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    let mark_err = mark_fut.await.unwrap_err();
    assert_eq!(mark_err.code, ErrorCode::Forbidden);
}

/// Verifies `invites.list`, `audit.list`, and `audit.exportCsv` omit private channel IDs that the
/// caller cannot access while keeping visible channels intact.
#[sqlx::test]
async fn hidden_private_channel_ids_omitted_from_invites_and_audit_log(db: PgPool) {
    let mailbox = MailBox::new();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let _ada_mail = mailbox.next_email().await;
    let owner2 = owner.invite("Owen", Role::Owner).await;
    let _owen_mail = mailbox.next_email().await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let _amy_mail = mailbox.next_email().await;
    let bob = owner.invite("Bob", Role::Member).await;
    let _bob_mail = mailbox.next_email().await;
    let gus = owner.invite("Gus", Role::Guest).await;
    let _gus_mail = mailbox.next_email().await;

    let pub_ch = owner.call(CreateChannel { name: "open".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    // Private channel only Ada belongs to; neither Owen (another owner) nor Amy (admin) is in it.
    let secret_ch = owner.call(CreateChannel { name: "hush".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;

    let sent = owner
        .call(SendInvite {
            email: "guest@partner.example".into(),
            role: Role::Guest,
            expires_in_days: 7,
            channels: vec![pub_ch, secret_ch],
            guest_expires_at: None,
        })
        .await
        .unwrap();
    let _inv_mail = mailbox.next_email().await;
    assert_eq!(sent.guest_channels, vec![pub_ch, secret_ch]);

    // Ada sees both channels in `invites.list`; Amy and Owen see only the public channel.
    let ada_inv = owner.call(ListInvites::default()).await.unwrap().invites.into_iter().find(|i| i.id == sent.id).unwrap();
    assert_eq!(ada_inv.guest_channels, vec![pub_ch, secret_ch]);
    let amy_inv = admin.call(ListInvites::default()).await.unwrap().invites.into_iter().find(|i| i.id == sent.id).unwrap();
    assert_eq!(amy_inv.guest_channels, vec![pub_ch]);
    let owen_inv = owner2.call(ListInvites::default()).await.unwrap().invites.into_iter().find(|i| i.id == sent.id).unwrap();
    assert_eq!(owen_inv.guest_channels, vec![pub_ch]);

    // Both `guest.access_updated` and `member.role_changed` write `details.channels`; Owen must
    // not see `#hush`'s ID in `audit.list` or `audit.exportCsv`, while Ada still sees it.
    owner.call(SetGuestAccess { member: gus.member(), channels: Some(vec![pub_ch, secret_ch]), expires_at: Update::Keep }).await.unwrap();
    owner
        .call(SetRole { member: bob.member(), role: Role::Guest, channels: vec![pub_ch, secret_ch], guest_expires_at: None })
        .await
        .unwrap();

    let secret_str = secret_ch.to_string();
    let pub_str = pub_ch.to_string();

    let owen_audit = owner2.call(ListAuditLog { after: None, limit: Some(50) }).await.unwrap().entries;
    let owen_json = serde_json::to_string(&owen_audit).unwrap();
    assert!(!owen_json.contains(&secret_str), "hidden private channel ID leaked into audit.list");
    for action in ["guest.access_updated", "member.role_changed"] {
        let entry = owen_audit.iter().find(|e| e.action == action).expect("expected audit entry");
        assert_eq!(entry.details["channels"], serde_json::json!([pub_ch]));
    }
    let owen_csv = owner2.call(ExportAuditCsv::default()).await.unwrap().csv;
    assert!(!owen_csv.contains(&secret_str), "hidden private channel ID leaked into audit.exportCsv");
    assert!(owen_csv.contains(&pub_str));

    let ada_audit = owner.call(ListAuditLog { after: None, limit: Some(50) }).await.unwrap().entries;
    for action in ["guest.access_updated", "member.role_changed"] {
        let entry = ada_audit.iter().find(|e| e.action == action).expect("expected audit entry");
        assert_eq!(entry.details["channels"], serde_json::json!([pub_ch, secret_ch]));
    }
    let ada_csv = owner.call(ExportAuditCsv::default()).await.unwrap().csv;
    assert!(ada_csv.contains(&secret_str));
}

/// Verifies `members.reactivate` clears a guest's previous future end date when `guest_expires_at`
/// is omitted, matching the method contract.
#[sqlx::test]
async fn reactivate_clears_future_guest_end_date_when_omitted(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let _ada_mail = mailbox.next_email().await;
    let alpha = owner.call(CreateChannel { name: "alpha".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let future_expiry = clock.now() + SignedDuration::from_hours(2);
    owner
        .call(SendInvite {
            email: "gus@partner.example".into(),
            role: Role::Guest,
            expires_in_days: 7,
            channels: vec![alpha],
            guest_expires_at: Some(future_expiry),
        })
        .await
        .unwrap();
    let gus_code = extract_invite_code(&mailbox.next_email().await);
    let mut gus = Person::stranger(&address);
    let sess = gus.call(SignUp { email: "gus@partner.example".into(), name: "Gus".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    gus.token = Some(sess.token);
    let _gus_mail = mailbox.next_email().await;
    gus.workspace = Some(gus.call(AcceptInvite { code: gus_code }).await.unwrap());

    // Deactivate before the 2-hour end date passes, then reactivate without specifying a new date.
    owner.call(Deactivate { member: gus.member() }).await.unwrap();
    let reactivated = owner.call(Reactivate { member: gus.member(), guest_expires_at: None }).await.unwrap();
    assert_eq!(reactivated.guest_expires_at, None);

    // Advancing past the old 2-hour end date must not expire the reactivated guest.
    clock.advance(Duration::from_secs(3 * 3600));
    assert!(gus.call(Boot {}).await.is_ok());
}
