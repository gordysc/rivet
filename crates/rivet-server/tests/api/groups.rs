//! User groups: CRUD, handles, permissions, default channels, guest visibility, mentions and audit logs.

use std::time::Duration;

use jiff::SignedDuration;
use rivet_core::account::{Secret, SignUp};
use rivet_core::admin::{Deactivate, ListAuditLog, SendInvite, UpdateWorkspaceSettings};
use rivet_core::channel::{
    Archive, Create as CreateChannel, Invite as InviteToChannel, Join as JoinChannel, MakePrivate, MarkRead, Remove as RemoveFromChannel,
};
use rivet_core::group::{
    Create as CreateGroup, Disable as DisableGroup, Enable as EnableGroup, Group, List as ListGroups, Members as GroupMembers, SetMembers,
    Update as UpdateGroup,
};
use rivet_core::member::{SetDnd, Update as FieldUpdate};
use rivet_core::message::{Edit as EditMessage, Post as PostMessage};
use rivet_core::search::{Messages as SearchMessages, Sort as SearchSort};
use rivet_core::thread::{Get as GetThread, List as ListThreads, Unfollow as UnfollowThread};
use rivet_core::workspace::{AcceptInvite, Role, WhoCan};
use rivet_core::{ErrorCode, Event, GroupId, markup};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::mail::Mailer;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Gateway, MailBox, PASSWORD, Person, serve, serve_with};

/// Extracts the `rvi_...` invite token from an invitation email body.
fn extract_invite_code(email: &str) -> Secret {
    let token = email
        .split_whitespace()
        .find(|word| word.starts_with("rvi_"))
        .map(|word| word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-'))
        .unwrap_or_else(|| panic!("no invite code found in email:\n{email}"));
    Secret::new(token)
}

/// Formats a user group mention token for `id`.
fn group_tag(id: GroupId) -> String {
    format!("<!subteam^{id}>")
}

/// Verifies group lifecycle, `manage_groups` workspace setting, handle collisions and reserved
/// words, cross-workspace and private-channel refusals, disabled-group refusals, live events, and
/// audit log entries.
#[sqlx::test]
async fn group_lifecycle_permissions_refusals_and_audit_log(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada Lovelace").await;
    let admin = owner.invite("Alan Turing", Role::Admin).await;
    let bob = owner.invite("Bob Builder", Role::Member).await;
    let gus = owner.invite("Gus Guest", Role::Guest).await;
    let outsider = Person::founder(&address, "Grace Hopper").await;

    let general = owner.channel("general").await;
    let pub_chan =
        owner.call(CreateChannel { name: "design-crit".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let owner_private =
        owner.call(CreateChannel { name: "secret-board".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let admin_private =
        admin.call(CreateChannel { name: "admin-secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let archived_pub =
        owner.call(CreateChannel { name: "old-design".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    owner.call(Archive { channel: archived_pub }).await.unwrap();
    let outsider_channel = outsider.channel("general").await;

    // Default `manage_groups` policy is `WhoCan::Admins`.
    assert_eq!(owner.boot().await.workspace.settings.manage_groups, WhoCan::Admins);
    assert_eq!(
        bob.refused(CreateGroup {
            name: "Design".into(),
            handle: "design".into(),
            description: String::new(),
            default_channels: vec![],
            members: vec![],
        })
        .await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        gus.refused(CreateGroup {
            name: "Design".into(),
            handle: "design".into(),
            description: String::new(),
            default_channels: vec![],
            members: vec![],
        })
        .await,
        ErrorCode::Forbidden
    );

    // Reserved handles, member handle collisions, invalid default channels and foreign IDs are refused.
    for reserved in ["channel", "here", "everyone", "all", "subteam", "@HERE"] {
        assert_eq!(
            admin
                .refused(CreateGroup {
                    name: "Reserved".into(),
                    handle: reserved.into(),
                    description: String::new(),
                    default_channels: vec![],
                    members: vec![],
                })
                .await,
            ErrorCode::Invalid
        );
    }
    // Collides with Ada's display_name ("Ada") case-insensitively.
    assert_eq!(
        admin
            .refused(CreateGroup {
                name: "Ada Team".into(),
                handle: "Ada".into(),
                description: String::new(),
                default_channels: vec![],
                members: vec![],
            })
            .await,
        ErrorCode::Conflict
    );
    // Joined private channel -> Invalid; unjoined private channel -> NotFound; archived -> Forbidden.
    assert_eq!(
        admin
            .refused(CreateGroup {
                name: "Bad".into(),
                handle: "bad-priv".into(),
                description: String::new(),
                default_channels: vec![admin_private],
                members: vec![],
            })
            .await,
        ErrorCode::Invalid
    );
    assert_eq!(
        admin
            .refused(CreateGroup {
                name: "Bad".into(),
                handle: "bad-hidden".into(),
                description: String::new(),
                default_channels: vec![owner_private],
                members: vec![],
            })
            .await,
        ErrorCode::NotFound
    );
    assert_eq!(
        admin
            .refused(CreateGroup {
                name: "Bad".into(),
                handle: "bad-arch".into(),
                description: String::new(),
                default_channels: vec![archived_pub],
                members: vec![],
            })
            .await,
        ErrorCode::Forbidden
    );
    // Foreign workspace channel or member -> NotFound.
    assert_eq!(
        admin
            .refused(CreateGroup {
                name: "Bad".into(),
                handle: "bad-ws-ch".into(),
                description: String::new(),
                default_channels: vec![outsider_channel],
                members: vec![],
            })
            .await,
        ErrorCode::NotFound
    );
    assert_eq!(
        admin
            .refused(CreateGroup {
                name: "Bad".into(),
                handle: "bad-ws-mem".into(),
                description: String::new(),
                default_channels: vec![],
                members: vec![outsider.member()],
            })
            .await,
        ErrorCode::NotFound
    );

    // Open a gateway as Bob to verify live `GroupUpdated` events.
    let mut bob_ws = bob.listen().await;

    // Admin creates `@design` with a public default channel and Bob as an initial member.
    let created = admin
        .call(CreateGroup {
            name: "Design".into(),
            handle: "@Design".into(),
            description: "Product design".into(),
            default_channels: vec![pub_chan],
            members: vec![bob.member()],
        })
        .await
        .unwrap();
    assert_eq!(created.handle, "design");
    assert_eq!(created.default_channels, [pub_chan]);
    assert_eq!(created.member_count, 1);
    assert!(!created.disabled);

    // Bob receives `ChannelJoined` for `#design-crit` and `GroupUpdated` for `@design`.
    let mut saw_group_created = false;
    let mut saw_joined_default = false;
    for _ in 0..4 {
        let (_, event) = bob_ws.event().await;
        match event {
            Event::GroupUpdated { group } if group.id == created.id && group.handle == "design" => {
                saw_group_created = true;
                break;
            }
            Event::ChannelJoined { entry } if entry.channel.id == pub_chan => {
                saw_joined_default = true;
            }
            _ => {}
        }
    }
    assert!(saw_joined_default, "initial member should join default public channel");
    assert!(saw_group_created, "open client should receive GroupUpdated on create");

    // Duplicate handle in the same workspace is refused, while another workspace may use `@design`.
    assert_eq!(
        owner
            .refused(CreateGroup {
                name: "Design 2".into(),
                handle: "design".into(),
                description: String::new(),
                default_channels: vec![],
                members: vec![],
            })
            .await,
        ErrorCode::Conflict
    );
    let other_design = outsider
        .call(CreateGroup {
            name: "Other Design".into(),
            handle: "design".into(),
            description: String::new(),
            default_channels: vec![],
            members: vec![],
        })
        .await
        .unwrap();
    assert_eq!(other_design.handle, "design");

    // Cross-workspace calls against `created.id` are all refused with `NotFound`.
    assert_eq!(
        outsider
            .refused(UpdateGroup { group: created.id, name: Some("X".into()), handle: None, description: None, default_channels: None })
            .await,
        ErrorCode::NotFound
    );
    assert_eq!(outsider.refused(SetMembers { group: created.id, members: vec![] }).await, ErrorCode::NotFound);
    assert_eq!(outsider.refused(DisableGroup { group: created.id }).await, ErrorCode::NotFound);
    assert_eq!(outsider.refused(EnableGroup { group: created.id }).await, ErrorCode::NotFound);
    assert_eq!(outsider.refused(GroupMembers { group: created.id, query: String::new(), after: None }).await, ErrorCode::NotFound);

    // Update name, handle, description and default channels.
    let updated = admin
        .call(UpdateGroup {
            group: created.id,
            name: Some("Brand Design".into()),
            handle: Some("brand".into()),
            description: Some("Brand and visual systems".into()),
            default_channels: Some(vec![general, pub_chan]),
        })
        .await
        .unwrap();
    assert_eq!(updated.name, "Brand Design");
    assert_eq!(updated.handle, "brand");
    assert_eq!(updated.description, "Brand and visual systems");
    assert_eq!(updated.default_channels.len(), 2);

    // Disable keeps data, hides from default `groups.list`, stays in `include_disabled` and `boot`,
    // refuses edits and member changes, and blocks reuse of its handle.
    let disabled = admin.call(DisableGroup { group: created.id }).await.unwrap();
    assert!(disabled.disabled);
    assert_eq!(disabled.member_count, 1);
    assert!(owner.call(ListGroups { include_disabled: false }).await.unwrap().groups.is_empty());
    let all_groups = owner.call(ListGroups { include_disabled: true }).await.unwrap().groups;
    assert_eq!(all_groups.len(), 1);
    assert!(all_groups[0].disabled);
    assert!(owner.boot().await.groups.iter().any(|g| g.id == created.id && g.disabled));
    assert_eq!(owner.call(GroupMembers { group: created.id, query: String::new(), after: None }).await.unwrap().members, [bob.member()]);
    assert_eq!(
        admin
            .refused(UpdateGroup { group: created.id, name: Some("Nope".into()), handle: None, description: None, default_channels: None })
            .await,
        ErrorCode::Conflict
    );
    assert_eq!(admin.refused(SetMembers { group: created.id, members: vec![] }).await, ErrorCode::Conflict);
    assert_eq!(
        admin
            .refused(CreateGroup {
                name: "Duplicate Disabled Handle".into(),
                handle: "brand".into(),
                description: String::new(),
                default_channels: vec![],
                members: vec![],
            })
            .await,
        ErrorCode::Conflict
    );

    // Enable restores editability and active listing.
    let enabled = admin.call(EnableGroup { group: created.id }).await.unwrap();
    assert!(!enabled.disabled);
    assert_eq!(owner.call(ListGroups { include_disabled: false }).await.unwrap().groups.len(), 1);

    // Workspace setting `manage_groups = Members` lets Bob manage groups while Guest stays forbidden.
    owner.call(UpdateWorkspaceSettings { manage_groups: Some(WhoCan::Members), ..Default::default() }).await.unwrap();
    let bob_updated = bob
        .call(UpdateGroup { group: created.id, name: Some("Design Team".into()), handle: None, description: None, default_channels: None })
        .await
        .unwrap();
    assert_eq!(bob_updated.name, "Design Team");
    assert_eq!(gus.refused(DisableGroup { group: created.id }).await, ErrorCode::Forbidden);

    // Workspace setting `manage_groups = Owners` blocks both Admin and Member; Admin cannot change it back.
    owner.call(UpdateWorkspaceSettings { manage_groups: Some(WhoCan::Owners), ..Default::default() }).await.unwrap();
    assert_eq!(
        admin.refused(UpdateWorkspaceSettings { manage_groups: Some(WhoCan::Admins), ..Default::default() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(admin.refused(DisableGroup { group: created.id }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(SetMembers { group: created.id, members: vec![bob.member()] }).await, ErrorCode::Forbidden);
    owner.call(SetMembers { group: created.id, members: vec![bob.member(), admin.member()] }).await.unwrap();

    // Audit log records every group management action and setting change.
    let audit = owner.call(ListAuditLog { after: None, limit: Some(50) }).await.unwrap();
    let actions: Vec<&str> = audit.entries.iter().map(|e| e.action.as_str()).collect();
    for expected in
        ["group.created", "group.updated", "group.disabled", "group.enabled", "group.members_updated", "workspace.settings_updated"]
    {
        assert!(actions.contains(&expected), "audit log missing {expected}: {actions:?}");
    }
}

/// Verifies adding members to a group joins eligible full members to active public default
/// channels, never adds guests to channels, never removes members from channels when removed from
/// the group, and updates default channels when a channel becomes private.
#[sqlx::test]
async fn default_channels_join_full_members_only_and_never_guests_or_remove(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Alan", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let carol = owner.invite("Carol", Role::Member).await;
    let dave = owner.invite("Dave", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;

    let design_room =
        owner.call(CreateChannel { name: "design-room".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let design_ops =
        admin.call(CreateChannel { name: "design-ops".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    // Create group with default channels and initial members Bob (Member) and Gus (Guest).
    let group = admin
        .call(CreateGroup {
            name: "Design".into(),
            handle: "design".into(),
            description: String::new(),
            default_channels: vec![design_room, design_ops],
            members: vec![bob.member(), gus.member()],
        })
        .await
        .unwrap();

    // Bob joined both default channels; Gus was NOT added to either channel.
    let bob_channels: Vec<_> = bob.boot().await.channels.into_iter().map(|c| c.channel.id).collect();
    assert!(bob_channels.contains(&design_room));
    assert!(bob_channels.contains(&design_ops));
    let gus_channels: Vec<_> = gus.boot().await.channels.into_iter().map(|c| c.channel.id).collect();
    assert!(!gus_channels.contains(&design_room), "guests must never be auto-joined to default channels");
    assert!(!gus_channels.contains(&design_ops), "guests must never be auto-joined to default channels");

    // Adding Carol joins her; removing Bob keeps Bob in `#design-room` and `#design-ops`.
    owner.call(SetMembers { group: group.id, members: vec![carol.member(), gus.member()] }).await.unwrap();
    let carol_channels: Vec<_> = carol.boot().await.channels.into_iter().map(|c| c.channel.id).collect();
    assert!(carol_channels.contains(&design_room));
    assert!(carol_channels.contains(&design_ops));
    let bob_channels_after: Vec<_> = bob.boot().await.channels.into_iter().map(|c| c.channel.id).collect();
    assert!(bob_channels_after.contains(&design_room), "removing from group must not remove from channels");
    assert!(bob_channels_after.contains(&design_ops), "removing from group must not remove from channels");

    // Archiving `#design-room` and making `#design-ops` private prevents Dave from joining either,
    // drops `#design-ops` from the group, and redacts `#design-ops` from audit rows for owners not in it.
    owner.call(Archive { channel: design_room }).await.unwrap();
    admin.call(MakePrivate { channel: design_ops }).await.unwrap();
    let refreshed = owner.call(ListGroups { include_disabled: false }).await.unwrap().groups;
    assert_eq!(refreshed[0].default_channels, [design_room]);

    let audit = owner.call(ListAuditLog { after: None, limit: Some(50) }).await.unwrap();
    let created_audit = audit.entries.iter().find(|e| e.action == "group.created").unwrap();
    let logged_channels = created_audit.details["default_channels"].as_array().unwrap();
    assert!(logged_channels.iter().any(|v| v.as_str() == Some(&design_room.to_string())));
    assert!(
        !logged_channels.iter().any(|v| v.as_str() == Some(&design_ops.to_string())),
        "hidden private channel ID must be redacted from group audit entries"
    );

    owner.call(SetMembers { group: group.id, members: vec![carol.member(), dave.member(), gus.member()] }).await.unwrap();
    let dave_channels: Vec<_> = dave.boot().await.channels.into_iter().map(|c| c.channel.id).collect();
    assert!(!dave_channels.contains(&design_room), "archived default channel cannot be auto-joined");
    assert!(!dave_channels.contains(&design_ops), "privatised channel cannot be auto-joined");
}

/// Guests see who is in a group only for people they share a channel with, only the default channels
/// they are in, and never who created it. `boot`, `groups.list` and live events agree, also after the
/// guest joins or leaves a default channel.
#[sqlx::test]
async fn guest_visibility_filters_group_members_and_default_channels(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let carol = owner.invite("Carol", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;

    let alpha = owner.call(CreateChannel { name: "alpha".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let beta = owner.call(CreateChannel { name: "beta".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    // Gus shares `#alpha` with Ada and Bob, but shares NO channel with Carol (who is not in `#alpha`).
    owner.call(InviteToChannel { channel: alpha, members: vec![bob.member(), gus.member()] }).await.unwrap();

    let mut gus_ws = gus.listen().await;

    let group = owner
        .call(CreateGroup {
            name: "Design".into(),
            handle: "design".into(),
            description: "Designers".into(),
            default_channels: vec![beta],
            members: vec![bob.member(), carol.member(), gus.member()],
        })
        .await
        .unwrap();
    assert_eq!(group.member_count, 3);
    assert_eq!(group.default_channels, [beta]);

    // Gus learns how many people are in the group, but not who created it or that `#beta` exists.
    loop {
        let (_, ev) = gus_ws.event().await;
        if let Event::GroupUpdated { group: seen } = ev {
            assert_eq!(seen.id, group.id);
            assert_eq!(seen.member_count, 3);
            assert_eq!(seen.created_by, None);
            assert!(seen.default_channels.is_empty());
            break;
        }
    }

    // Adding `#alpha` to default channels doesn't retroactively join Carol, so Carol stays hidden
    // from Gus while `#alpha` (which Gus is in) becomes visible and `#beta` stays hidden.
    owner
        .call(UpdateGroup { group: group.id, name: None, handle: None, description: None, default_channels: Some(vec![alpha, beta]) })
        .await
        .unwrap();
    loop {
        let (_, ev) = gus_ws.event().await;
        if let Event::GroupUpdated { group: seen } = ev
            && seen.id == group.id
            && seen.default_channels == [alpha]
        {
            assert_eq!(seen.member_count, 3);
            break;
        }
    }

    // Gus's `boot`, `groups.list` and `groups.members` all hide Carol and `#beta`.
    let gus_boot = gus.boot().await;
    let boot_group = gus_boot.groups.iter().find(|g| g.id == group.id).unwrap();
    assert_eq!(boot_group.member_count, 3);
    assert_eq!(boot_group.created_by, None);
    assert_eq!(boot_group.default_channels, [alpha]);

    let gus_list = gus.call(ListGroups { include_disabled: false }).await.unwrap().groups;
    assert_eq!(gus_list[0].member_count, 3);
    assert_eq!(gus_list[0].created_by, None);
    assert_eq!(gus_list[0].default_channels, [alpha]);

    let gus_members = gus.call(GroupMembers { group: group.id, query: String::new(), after: None }).await.unwrap().members;
    assert_eq!(gus_members, [bob.member(), gus.member()]);
    assert!(!gus_members.contains(&carol.member()));

    // Regular member Bob sees all 3 members and both default channels.
    let bob_members = bob.call(GroupMembers { group: group.id, query: String::new(), after: None }).await.unwrap().members;
    assert_eq!(bob_members, [bob.member(), carol.member(), gus.member()]);

    // Joining and leaving a default channel changes what Gus sees, without a new boot.
    owner.call(InviteToChannel { channel: beta, members: vec![gus.member()] }).await.unwrap();
    assert_eq!(next_group(&mut gus_ws).await.default_channels, [alpha, beta]);
    owner.call(RemoveFromChannel { channel: alpha, member: gus.member() }).await.unwrap();
    assert_eq!(next_group(&mut gus_ws).await.default_channels, [beta]);
    assert_eq!(gus.call(ListGroups { include_disabled: false }).await.unwrap().groups[0].default_channels, [beta]);
}

/// Waits for the next [`Event::GroupUpdated`] on `gateway` and returns its group.
async fn next_group(gateway: &mut Gateway) -> Group {
    loop {
        if let (_, Event::GroupUpdated { group }) = gateway.event().await {
            return group;
        }
    }
}

/// Verifies group mentions notify active group members in the channel once (even when also
/// mentioned directly), skip non-channel members, deactivated members, expired guests, code blocks,
/// escaped text and disabled groups, follow threads, update on edits, respect DND state, and still
/// render disabled group handles in search excerpts.
#[sqlx::test]
async fn group_mentions_notify_channel_members_once_and_reuse_direct_mention_path(db: PgPool) {
    let mailbox = MailBox::new();
    let clock = Clock::default();
    let options = AppOptions { mailer: Mailer::folder(mailbox.path()).unwrap(), clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let _ = mailbox.next_email().await;
    let bob = owner.invite("Bob", Role::Member).await;
    let _ = mailbox.next_email().await;
    let carol = owner.invite("Carol", Role::Member).await;
    let _ = mailbox.next_email().await;
    let dave = owner.invite("Dave", Role::Member).await;
    let _ = mailbox.next_email().await;
    let eve = owner.invite("Eve", Role::Member).await;
    let _ = mailbox.next_email().await;
    let frank = owner.invite("Frank", Role::Member).await;
    let _ = mailbox.next_email().await;

    let project = owner.call(CreateChannel { name: "project".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    // Everyone except Carol joins `#project`.
    owner
        .call(InviteToChannel { channel: project, members: vec![bob.member(), dave.member(), eve.member(), frank.member()] })
        .await
        .unwrap();

    // Invite Gus as a guest in `#project` expiring in 1 hour.
    let gus_expires = clock.now() + SignedDuration::from_hours(1);
    owner
        .call(SendInvite {
            email: "gus@partner.example".into(),
            role: Role::Guest,
            expires_in_days: 1,
            channels: vec![project],
            guest_expires_at: Some(gus_expires),
        })
        .await
        .unwrap();
    let gus_code = extract_invite_code(&mailbox.next_email().await);
    let mut gus = Person::stranger(&address);
    let sess = gus.call(SignUp { email: "gus@partner.example".into(), name: "Gus".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    gus.token = Some(sess.token);
    let _ = mailbox.next_email().await;
    gus.workspace = Some(gus.call(AcceptInvite { code: gus_code }).await.unwrap());

    // Create `@design` with Ada (author), Bob, Carol (not in `#project`), Dave, Eve, Frank, and Gus.
    let design = owner
        .call(CreateGroup {
            name: "Design".into(),
            handle: "design".into(),
            description: "Design team".into(),
            default_channels: vec![],
            members: vec![owner.member(), bob.member(), carol.member(), dave.member(), eve.member(), frank.member(), gus.member()],
        })
        .await
        .unwrap();

    // Deactivate Eve, set DND pause on Frank (2 hours), and advance clock past Gus's 1-hour expiry.
    owner.call(Deactivate { member: eve.member() }).await.unwrap();
    let dnd_until = clock.now() + SignedDuration::from_hours(3);
    frank.call(SetDnd { pause_until: FieldUpdate::Set(dnd_until), schedule: FieldUpdate::Keep }).await.unwrap();
    clock.advance(Duration::from_secs(3660));

    // Mark `#project` read for Bob, Dave and Frank before the mention.
    let seq_now = owner.boot().await.seq;
    for person in [&bob, &dave, &frank] {
        person.call(MarkRead { channel: project, seq: seq_now }).await.unwrap();
    }

    let mut bob_ws = bob.listen().await;

    // 1. Escaped text and code blocks must NOT mention anyone.
    let tag = group_tag(design.id);
    let escaped = markup::escape(&tag);
    owner.post(project, &format!("literal {escaped} and `{tag}`")).await;
    loop {
        let (_, ev) = bob_ws.event().await;
        if let Event::MessagePosted { mentions, .. } = ev {
            assert!(mentions.members.is_empty());
            assert!(mentions.groups.is_empty());
            break;
        }
    }

    // 2. Post mentioning `@design` AND directly mentioning `<@dave>` in `#project`.
    let msg1 = owner.post(project, &format!("Review needed {tag} and <@{}> for starlight", dave.member())).await;
    loop {
        let (_, ev) = bob_ws.event().await;
        if let Event::MessagePosted { message, mentions, .. } = ev
            && message.id == msg1.id
        {
            assert_eq!(mentions.groups, [design.id]);
            // Dave (direct + group), Bob, Frank (active + DND) are each listed once.
            // Ada (author), Carol (not in channel), Eve (deactivated), Gus (expired) are excluded.
            assert_eq!(mentions.members.len(), 3, "unexpected mentions: {:?}", mentions.members);
            assert!(mentions.members.contains(&bob.member()));
            assert!(mentions.members.contains(&dave.member()));
            assert!(mentions.members.contains(&frank.member()));
            assert!(!mentions.members.contains(&owner.member()));
            assert!(!mentions.members.contains(&carol.member()));
            assert!(!mentions.members.contains(&eve.member()));
            assert!(!mentions.members.contains(&gus.member()));
            break;
        }
    }

    // Verify unread mention counts from `boot`: Bob = 1, Dave = 1 (counted once!), Frank = 1 (DND active).
    for (label, person) in [("Bob", &bob), ("Dave", &dave), ("Frank", &frank)] {
        let entry = person.boot().await.channels.into_iter().find(|c| c.channel.id == project).unwrap();
        assert_eq!(entry.membership.mentions, 1, "{label} should have exactly 1 unread mention");
    }
    assert!(frank.boot().await.members.iter().find(|m| m.id == frank.member()).unwrap().is_paused(clock.now()));
    // Carol was not in `#project`, so joining now gives 0 unread mentions.
    carol.call(JoinChannel { channel: project }).await.unwrap();
    let carol_entry = carol.boot().await.channels.into_iter().find(|c| c.channel.id == project).unwrap();
    assert_eq!(carol_entry.membership.mentions, 0);

    // 3. Editing a message adds and removes group mentions identically to direct mentions.
    let plain_msg = owner.post(project, "plain update").await;
    // Drain MessagePosted for `plain_msg` on Bob's socket.
    loop {
        let (_, ev) = bob_ws.event().await;
        if let Event::MessagePosted { message, .. } = ev
            && message.id == plain_msg.id
        {
            break;
        }
    }
    owner.call(EditMessage { message: plain_msg.id, text: format!("plain update for {tag}"), blocks: None }).await.unwrap();
    loop {
        let (_, ev) = bob_ws.event().await;
        if let Event::MembershipUpdated { channel, membership } = ev
            && channel == project
        {
            assert_eq!(membership.mentions, 2);
            break;
        }
    }
    owner.call(EditMessage { message: plain_msg.id, text: "plain update resolved".into(), blocks: None }).await.unwrap();
    loop {
        let (_, ev) = bob_ws.event().await;
        if let Event::MembershipUpdated { channel, membership } = ev
            && channel == project
        {
            assert_eq!(membership.mentions, 1);
            break;
        }
    }

    // 4. Thread following: a reply mentioning `@design` subscribes Bob (even after explicit unfollow).
    let root = owner.post(project, "thread root").await;
    bob.call(UnfollowThread { channel: project, thread: root.id }).await.unwrap();
    let _reply = owner
        .call(PostMessage {
            channel: project,
            text: format!("paging {tag}"),
            thread: Some(root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let bob_thread = bob.call(GetThread { channel: project, thread: root.id }).await.unwrap().thread.unwrap();
    assert_eq!(bob_thread.unread, 1);
    assert!(bob_thread.has_mention);
    assert_eq!(bob.call(ListThreads { cursor: None, limit: Some(10) }).await.unwrap().threads.len(), 1);

    // 5. Disabled group cannot be mentioned, while old messages still render `@design` in search.
    let seq_before_disable = owner.boot().await.seq;
    bob.call(MarkRead { channel: project, seq: seq_before_disable }).await.unwrap();
    owner.call(DisableGroup { group: design.id }).await.unwrap();

    let disabled_msg = owner.post(project, &format!("calling {tag} while disabled")).await;
    loop {
        let (_, ev) = bob_ws.event().await;
        if let Event::MessagePosted { message, mentions, .. } = ev
            && message.id == disabled_msg.id
        {
            assert!(mentions.members.is_empty(), "disabled group must not notify members");
            assert!(mentions.groups.is_empty(), "disabled group must not be reported as mentioned");
            break;
        }
    }
    let bob_after_disabled = bob.boot().await.channels.into_iter().find(|c| c.channel.id == project).unwrap();
    assert_eq!(bob_after_disabled.membership.mentions, 0);

    // Search excerpt for `msg1` still shows `@design` even while the group is disabled.
    let search = owner
        .call(SearchMessages { query: "starlight".into(), sort: SearchSort::Newest, zone: None, after: None, limit: Some(10) })
        .await
        .unwrap();
    assert_eq!(search.hits.len(), 1);
    assert!(
        search.hits[0].excerpt.text.contains("@design"),
        "old message should still render disabled group's handle, got: {:?}",
        search.hits[0].excerpt.text
    );

    // Re-enabling `@design` restores group mentions.
    owner.call(EnableGroup { group: design.id }).await.unwrap();
    let reenabled_msg = owner.post(project, &format!("welcome back {tag}")).await;
    loop {
        let (_, ev) = bob_ws.event().await;
        if let Event::MessagePosted { message, mentions, .. } = ev
            && message.id == reenabled_msg.id
        {
            assert_eq!(mentions.groups, [design.id]);
            assert!(mentions.members.contains(&bob.member()));
            break;
        }
    }
    let bob_after_reenable = bob.boot().await.channels.into_iter().find(|c| c.channel.id == project).unwrap();
    assert_eq!(bob_after_reenable.membership.mentions, 1);
}
