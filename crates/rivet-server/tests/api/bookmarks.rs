//! Channel bookmarks: adding, editing, moving, removing, URL validation, permissions and limits.

use rivet_core::bookmarks::{Add, List, MAX_BOOKMARKS, MAX_TITLE, MAX_URL, Move, Remove, Update};
use rivet_core::channel::{Archive, Create, Invite, OpenDirect};
use rivet_core::workspace::Role;
use rivet_core::{BookmarkId, ErrorCode, Event};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{Person, serve};

/// Tests adding, updating, moving, removing and listing bookmarks with live gateway events.
#[sqlx::test]
async fn bookmarks_crud_move_and_events(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;

    let (mut bob_ws, mut eve_ws) = (bob.listen().await, eve.listen().await);

    let a = ada
        .call(Add { channel: general, title: "Runbook".into(), url: "https://docs.example.com/runbook".into(), emoji: Some("book".into()) })
        .await
        .unwrap();
    assert_eq!((a.position, a.emoji.as_deref()), (0, Some("book")));
    assert_eq!(bob_ws.event().await.1, Event::BookmarkAdded { bookmark: a.clone() });

    let b =
        bob.call(Add { channel: general, title: "Dashboard".into(), url: "http://metrics.example.com".into(), emoji: None }).await.unwrap();
    assert_eq!((b.position, b.emoji.as_deref()), (1, None));
    assert_eq!(bob_ws.event().await.1, Event::BookmarkAdded { bookmark: b.clone() });

    let c = ada
        .call(Add { channel: general, title: "Releases".into(), url: "https://example.com/releases".into(), emoji: Some("rocket".into()) })
        .await
        .unwrap();
    assert_eq!(c.position, 2);
    assert_eq!(bob_ws.event().await.1, Event::BookmarkAdded { bookmark: c.clone() });

    // Update title and URL while keeping emoji untouched, then set and clear emoji.
    let updated_a = bob
        .call(Update {
            bookmark: a.id,
            title: Some("On-call runbook".into()),
            url: Some("https://docs.example.com/oncall".into()),
            emoji: None,
        })
        .await
        .unwrap();
    assert_eq!(
        (updated_a.title.as_str(), updated_a.url.as_str(), updated_a.emoji.as_deref()),
        ("On-call runbook", "https://docs.example.com/oncall", Some("book"))
    );
    assert_eq!(bob_ws.event().await.1, Event::BookmarkUpdated { bookmark: updated_a.clone() });

    let cleared_a = ada.call(Update { bookmark: a.id, title: None, url: None, emoji: Some(String::new()) }).await.unwrap();
    assert_eq!(cleared_a.emoji, None);
    assert_eq!(bob_ws.event().await.1, Event::BookmarkUpdated { bookmark: cleared_a });

    // No-op update emits no event.
    ada.call(Update { bookmark: b.id, title: Some("Dashboard".into()), url: None, emoji: None }).await.unwrap();
    bob_ws.assert_quiet().await;

    // Move C from 2 to 0 -> [C, A, B].
    let moved_out = ada.call(Move { bookmark: c.id, position: 0 }).await.unwrap();
    let ids = |items: &[rivet_core::bookmarks::Bookmark]| -> Vec<(BookmarkId, u32)> { items.iter().map(|i| (i.id, i.position)).collect() };
    assert_eq!(ids(&moved_out.bookmarks), [(c.id, 0), (a.id, 1), (b.id, 2)]);
    let (reordered_seq, reordered_event) = bob_ws.event().await;
    assert_eq!(reordered_event, Event::BookmarksReordered { channel: general, order: vec![c.id, a.id, b.id] });
    assert_eq!(moved_out.seq, reordered_seq);

    // Move C past the end clamps to the last slot -> [A, B, C].
    let moved_end = bob.call(Move { bookmark: c.id, position: 99 }).await.unwrap().bookmarks;
    assert_eq!(ids(&moved_end), [(a.id, 0), (b.id, 1), (c.id, 2)]);
    assert_eq!(bob_ws.event().await.1, Event::BookmarksReordered { channel: general, order: vec![a.id, b.id, c.id] });

    // Moving to the current position is a no-op with no event.
    bob.call(Move { bookmark: b.id, position: 1 }).await.unwrap();
    bob_ws.assert_quiet().await;

    // Removing A compacts positions of B and C to 0 and 1.
    ada.call(Remove { bookmark: a.id }).await.unwrap();
    assert_eq!(bob_ws.event().await.1, Event::BookmarkRemoved { channel: general, bookmark: a.id });
    let after_remove = ada.call(List { channel: general }).await.unwrap().bookmarks;
    assert_eq!(ids(&after_remove), [(b.id, 0), (c.id, 1)]);

    // Direct messages support bookmarks too.
    let dm = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;
    let dm_bm = ada.call(Add { channel: dm, title: "1:1 doc".into(), url: "https://example.com/1-1".into(), emoji: None }).await.unwrap();
    assert_eq!(bob.call(List { channel: dm }).await.unwrap().bookmarks, [dm_bm]);

    eve_ws.assert_quiet().await;
}

/// Checks URL/title/emoji validation, error privacy, permissions, archived channels and limits.
#[sqlx::test]
async fn bookmarks_validation_permissions_archived_and_limit(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let admin = ada.invite("Al", Role::Admin).await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let guest_in = ada.invite("Ginny", Role::Guest).await;
    let guest_out = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let open = bob.call(Create { name: "open".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let secret = bob.call(Create { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    bob.call(Invite { channel: open, members: vec![guest_in.member()] }).await.unwrap();

    // Disallowed schemes, malformed links and over-long URLs are refused without echoing the URL.
    let long_url = format!("https://example.com/{}", "a".repeat(MAX_URL));
    for bad_url in [
        "",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "ftp://example.com/secret",
        "https://",
        "http:///no-host",
        "https:///no-host",
        "http:/single-slash",
        "https://example.com/secret\npath",
        long_url.as_str(),
    ] {
        let err = bob.call(Add { channel: open, title: "Link".into(), url: bad_url.into(), emoji: None }).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid, "bad URL {bad_url:?} should be Invalid");
        if !bad_url.is_empty() {
            assert!(!err.message.contains(bad_url), "error leaked URL: {}", err.message);
        }
    }

    // Bad titles and emoji are refused without echoing the title.
    let long_title = "t".repeat(MAX_TITLE + 1);
    for bad_title in ["", "   ", "secret\ntitle", long_title.as_str()] {
        let err =
            bob.call(Add { channel: open, title: bad_title.into(), url: "https://example.com".into(), emoji: None }).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        if !bad_title.trim().is_empty() {
            assert!(!err.message.contains(bad_title.trim()), "error leaked title: {}", err.message);
        }
    }
    assert_eq!(
        bob.refused(Add { channel: open, title: "Docs".into(), url: "https://example.com".into(), emoji: Some("<script>".into()) }).await,
        ErrorCode::Invalid
    );

    let open_bm = bob.call(Add { channel: open, title: "Spec".into(), url: "https://example.com/spec".into(), emoji: None }).await.unwrap();
    let secret_bm =
        bob.call(Add { channel: secret, title: "Secret".into(), url: "https://example.com/secret".into(), emoji: None }).await.unwrap();

    // Outsiders to private channels, outsider guests and other workspaces get NotFound.
    for (person, channel, bm) in
        [(&guest_out, open, open_bm.id), (&cleo, secret, secret_bm.id), (&admin, secret, secret_bm.id), (&eve, open, open_bm.id)]
    {
        assert_eq!(person.refused(List { channel }).await, ErrorCode::NotFound);
        assert_eq!(
            person.refused(Add { channel, title: "X".into(), url: "https://example.com".into(), emoji: None }).await,
            ErrorCode::NotFound
        );
        assert_eq!(person.refused(Update { bookmark: bm, title: Some("Y".into()), url: None, emoji: None }).await, ErrorCode::NotFound);
        assert_eq!(person.refused(Move { bookmark: bm, position: 0 }).await, ErrorCode::NotFound);
        assert_eq!(person.refused(Remove { bookmark: bm }).await, ErrorCode::NotFound);
    }

    // Unjoined member and guest inside channel can list, but get Forbidden on all mutations.
    for person in [&cleo, &guest_in] {
        assert_eq!(person.call(List { channel: open }).await.unwrap().bookmarks.len(), 1);
        assert_eq!(
            person.refused(Add { channel: open, title: "X".into(), url: "https://example.com".into(), emoji: None }).await,
            ErrorCode::Forbidden
        );
        assert_eq!(
            person.refused(Update { bookmark: open_bm.id, title: Some("Y".into()), url: None, emoji: None }).await,
            ErrorCode::Forbidden
        );
        assert_eq!(person.refused(Move { bookmark: open_bm.id, position: 0 }).await, ErrorCode::Forbidden);
        assert_eq!(person.refused(Remove { bookmark: open_bm.id }).await, ErrorCode::Forbidden);
    }

    // Admin outside a public channel can manage its bookmarks.
    let edited = admin.call(Update { bookmark: open_bm.id, title: Some("Updated spec".into()), url: None, emoji: None }).await.unwrap();
    assert_eq!(edited.title, "Updated spec");

    // Archived channels allow listing, but refuse all mutations.
    bob.call(Archive { channel: open }).await.unwrap();
    assert_eq!(bob.call(List { channel: open }).await.unwrap().bookmarks.len(), 1);
    assert_eq!(
        bob.refused(Add { channel: open, title: "New".into(), url: "https://example.com".into(), emoji: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        bob.refused(Update { bookmark: open_bm.id, title: Some("Nope".into()), url: None, emoji: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(bob.refused(Move { bookmark: open_bm.id, position: 0 }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Remove { bookmark: open_bm.id }).await, ErrorCode::Forbidden);

    // Channel limit of 100 bookmarks: seed 99, add 100th, refuse 101st, remove one and add again.
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let full = ada.call(Create { name: "full-bm".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    sqlx::query(
        "insert into bookmarks (id, workspace_id, channel_id, title, url, position, created_by)
         select gen_random_uuid(), $1, $2, 'Link ' || i, 'https://example.com/' || i, i, $3
           from generate_series(0, $4) i",
    )
    .bind(workspace)
    .bind(full)
    .bind(ada.member())
    .bind(i32::try_from(MAX_BOOKMARKS - 2).unwrap())
    .execute(&db)
    .await
    .unwrap();

    let hundredth =
        ada.call(Add { channel: full, title: "Link 99".into(), url: "https://example.com/99".into(), emoji: None }).await.unwrap();
    assert_eq!(hundredth.position, u32::try_from(MAX_BOOKMARKS - 1).unwrap());
    assert_eq!(
        ada.refused(Add { channel: full, title: "Overflow".into(), url: "https://example.com/100".into(), emoji: None }).await,
        ErrorCode::Invalid
    );
    ada.call(Remove { bookmark: hundredth.id }).await.unwrap();
    ada.call(Add { channel: full, title: "Fits now".into(), url: "https://example.com/fits".into(), emoji: None }).await.unwrap();
    assert_eq!(ada.call(List { channel: full }).await.unwrap().bookmarks.len(), MAX_BOOKMARKS);
}
