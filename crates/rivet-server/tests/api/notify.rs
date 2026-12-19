//! Member notification preferences and per-channel overrides: defaults, privacy, sync, and limits.

use rivet_core::account::{Secret, SignIn, SignInOutput};
use rivet_core::channel::{Create, Invite, OpenDirect, SetPreferences};
use rivet_core::notify::{ChannelLevel, ChannelOverride, Get, Level, MAX_KEYWORD_LEN, MAX_KEYWORDS, Preferences, Set, SetChannel};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, Event};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{PASSWORD, Person, serve};

/// Defaults match Slack, partial updates leave omitted fields alone, and changes sync only to the
/// member's own devices (never to admins or other workspaces).
#[sqlx::test]
async fn workspace_preferences_defaults_updates_and_privacy(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;

    // Defaults from `notifications.get` and `workspaces.boot`.
    let expected_default = Preferences::default();
    assert_eq!(bob.call(Get {}).await.unwrap(), expected_default);
    assert_eq!(bob.boot().await.notifications, expected_default);

    // Sign Bob in on a second device, then connect Ada (owner) and Eve (another workspace).
    let SignInOutput::SignedIn { session: phone_session } =
        Person::stranger(&address).call(SignIn { email: "bob@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let bobs_phone = Person { token: Some(phone_session.token), ..bob.clone() };
    let (mut phone_ws, mut ada_ws, mut eve_ws) = (bobs_phone.listen().await, ada.listen().await, eve.listen().await);

    // Partial update: change level and keywords only; other fields keep their defaults.
    let updated = bob
        .call(Set {
            level: Some(Level::All),
            keywords: Some(vec!["  Deploy  ".into(), "deploy".into(), "prod   outage".into()]),
            ..Set::default()
        })
        .await
        .unwrap();
    let expected = Preferences {
        level: Level::All,
        thread_replies: true,
        keywords: vec!["Deploy".into(), "prod outage".into()],
        show_preview: true,
        sound: true,
    };
    assert_eq!(updated, expected);
    assert_eq!(bob.call(Get {}).await.unwrap(), expected);
    assert_eq!(bob.boot().await.notifications, expected);
    assert_eq!(phone_ws.event().await.1, Event::NotificationsUpdated { preferences: expected.clone() });

    // Partial update of the remaining flags preserves level and keywords.
    let updated2 =
        bob.call(Set { thread_replies: Some(false), show_preview: Some(false), sound: Some(false), ..Set::default() }).await.unwrap();
    let expected2 = Preferences {
        level: Level::All,
        thread_replies: false,
        keywords: vec!["Deploy".into(), "prod outage".into()],
        show_preview: false,
        sound: false,
    };
    assert_eq!(updated2, expected2);
    assert_eq!(phone_ws.event().await.1, Event::NotificationsUpdated { preferences: expected2.clone() });

    // Empty update and identical update are no-ops and do not advance the log or emit events.
    let seq_before = bob.boot().await.seq;
    assert_eq!(bob.call(Set::default()).await.unwrap(), expected2);
    assert_eq!(bob.call(Set { level: Some(Level::All), sound: Some(false), ..Set::default() }).await.unwrap(), expected2);
    assert_eq!(bob.boot().await.seq, seq_before);
    phone_ws.assert_quiet().await;

    // Neither the workspace owner (Ada) nor another workspace (Eve) ever sees Bob's events or prefs.
    ada_ws.assert_quiet().await;
    eve_ws.assert_quiet().await;
    assert_eq!(ada.call(Get {}).await.unwrap(), Preferences::default());
    assert_eq!(ada.boot().await.notifications, Preferences::default());
}

/// Per-channel overrides support partial updates, preserve mute/star, reach only the caller's
/// devices, and work for guests and direct messages.
#[sqlx::test]
async fn channel_overrides_sync_privately_and_work_for_guests_and_dms(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Guest", Role::Guest).await;
    let general = ada.channel("general").await;
    let room = ada.call(Create { name: "guest-room".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: room, members: vec![guest.member()] }).await.unwrap();
    let dm = bob.call(OpenDirect { members: vec![ada.member()] }).await.unwrap().channel.id;

    // Default channel override on boot.
    let boot = bob.boot().await;
    let general_entry = boot.channels.iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(general_entry.membership.notifications, ChannelOverride::default());

    let SignInOutput::SignedIn { session: phone_session } =
        Person::stranger(&address).call(SignIn { email: "bob@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let bobs_phone = Person { token: Some(phone_session.token), ..bob.clone() };
    let (mut phone_ws, mut ada_ws) = (bobs_phone.listen().await, ada.listen().await);

    // Mute and star first, then change notification overrides and verify mute/star stay intact.
    bob.call(SetPreferences { channel: general, muted: Some(true), starred: Some(true) }).await.unwrap();
    let _ = phone_ws.event().await;

    let m1 = bob.call(SetChannel { channel: general, level: Some(ChannelLevel::All), mention_everyone: None }).await.unwrap();
    assert!(m1.muted && m1.starred);
    assert_eq!(m1.notifications, ChannelOverride { level: ChannelLevel::All, mention_everyone: true });
    assert_eq!(phone_ws.event().await.1, Event::MembershipUpdated { channel: general, membership: m1.clone() });

    // Partial update of `mention_everyone` keeps `level`.
    let m2 = bob.call(SetChannel { channel: general, level: None, mention_everyone: Some(false) }).await.unwrap();
    assert_eq!(m2.notifications, ChannelOverride { level: ChannelLevel::All, mention_everyone: false });
    assert_eq!(phone_ws.event().await.1, Event::MembershipUpdated { channel: general, membership: m2.clone() });

    // Repeating the same values is a no-op.
    let seq_before = bob.boot().await.seq;
    let m2_again = bob.call(SetChannel { channel: general, level: Some(ChannelLevel::All), mention_everyone: Some(false) }).await.unwrap();
    assert_eq!(m2_again, m2);
    assert_eq!(bob.boot().await.seq, seq_before);
    phone_ws.assert_quiet().await;

    // Boot returns the updated override for Bob, while Ada still sees her own defaults and no events.
    let bob_general = bob.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(bob_general.membership.notifications, m2.notifications);
    let ada_general = ada.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(ada_general.membership.notifications, ChannelOverride::default());
    ada_ws.assert_quiet().await;

    // Direct messages support overrides too.
    let dm_membership = bob.call(SetChannel { channel: dm, level: Some(ChannelLevel::Nothing), mention_everyone: None }).await.unwrap();
    assert_eq!(dm_membership.notifications, ChannelOverride { level: ChannelLevel::Nothing, mention_everyone: true });

    // Guests can manage both workspace preferences and overrides on channels they belong to.
    let guest_prefs =
        guest.call(Set { level: Some(Level::Nothing), keywords: Some(vec!["urgent".into()]), ..Set::default() }).await.unwrap();
    assert_eq!(guest_prefs.level, Level::Nothing);
    assert_eq!(guest_prefs.keywords, vec!["urgent"]);
    let guest_room = guest.call(SetChannel { channel: room, level: Some(ChannelLevel::All), mention_everyone: Some(false) }).await.unwrap();
    assert_eq!(guest_room.notifications, ChannelOverride { level: ChannelLevel::All, mention_everyone: false });
}

/// Invalid keywords and exceeded limits are refused without echoing keyword text.
#[sqlx::test]
async fn keyword_limits_and_validation_are_enforced(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;

    // Exceeding the maximum number of keywords fails.
    let too_many: Vec<String> = (0..=MAX_KEYWORDS).map(|i| format!("kw{i}")).collect();
    assert_eq!(ada.refused(Set { keywords: Some(too_many), ..Set::default() }).await, ErrorCode::Invalid);

    // Exceeding the maximum length of a keyword fails without echoing the text.
    let secret_long = format!("secret-{}", "x".repeat(MAX_KEYWORD_LEN));
    let err = ada.call(Set { keywords: Some(vec![secret_long.clone()]), ..Set::default() }).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert!(!err.message.contains("secret-"));

    // Empty or whitespace-only keyword fails.
    assert_eq!(ada.refused(Set { keywords: Some(vec!["   ".into()]), ..Set::default() }).await, ErrorCode::Invalid);

    // Multi-line or control-character keyword fails without echoing the text.
    let err = ada.call(Set { keywords: Some(vec!["private-word\nline2".into()]), ..Set::default() }).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert!(!err.message.contains("private-word"));

    // Exactly MAX_KEYWORDS entries of MAX_KEYWORD_LEN characters succeed.
    let at_limit: Vec<String> = (0..MAX_KEYWORDS).map(|i| format!("{i:02}{}", "a".repeat(MAX_KEYWORD_LEN - 2))).collect();
    let saved = ada.call(Set { keywords: Some(at_limit.clone()), ..Set::default() }).await.unwrap();
    assert_eq!(saved.keywords, at_limit);
}

/// Channels the caller isn't in, private channels, and channels in another workspace answer
/// "not found" so nothing leaks about whether they exist.
#[sqlx::test]
async fn inaccessible_and_other_workspace_channels_return_not_found(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;

    let private_ch = ada.call(Create { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let unjoined_public =
        ada.call(Create { name: "public-extra".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let eve_general = eve.channel("general").await;

    for channel in [private_ch, unjoined_public, eve_general, ChannelId::new()] {
        let code = bob.refused(SetChannel { channel, level: Some(ChannelLevel::All), mention_everyone: None }).await;
        assert_eq!(code, ErrorCode::NotFound);
    }

    // Calling notifications.get or notifications.set with another workspace header is refused.
    let bob_in_eves_workspace = Person { workspace: eve.workspace.clone(), ..bob.clone() };
    assert_eq!(bob_in_eves_workspace.refused(Get {}).await, ErrorCode::Forbidden);
    assert_eq!(bob_in_eves_workspace.refused(Set { level: Some(Level::All), ..Set::default() }).await, ErrorCode::Forbidden);
}
