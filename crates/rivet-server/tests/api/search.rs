//! Message search, file search, and the quick switcher.

use std::time::Duration;

use rivet_core::channel::{Create as CreateChannel, Join, OpenDirect};
use rivet_core::file::{Delete as DeleteFile, Rename as RenameFile};
use rivet_core::message::{Delete, Edit, Post, React};
use rivet_core::search::{
    FileHit, Files, FilesOutput, MAX_FILTERS, MAX_QUERY, MAX_TERMS, MessageHit, Messages, MessagesOutput, Quick, Sort,
};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, FileId, MessageId, markup};
use rivet_server::app::AppOptions;
use rivet_server::bus::Bus;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Person, serve, serve_with};

/// Builds a default relevance-sorted `search.messages` request.
fn search_req(query: &str) -> Messages {
    Messages { query: query.into(), zone: None, sort: Sort::Relevance, after: None, limit: None }
}

/// Builds a default relevance-sorted `search.files` request.
fn files_req(query: &str) -> Files {
    Files { query: query.into(), zone: None, sort: Sort::Relevance, after: None, limit: None }
}

/// Runs `search.messages` and returns only the matched message IDs in server order.
async fn find_ids(person: &Person, query: &str) -> Vec<MessageId> {
    person.call(search_req(query)).await.unwrap().hits.into_iter().map(|h| h.message.id).collect()
}

/// Runs `search.files` and returns only the matched file IDs in server order.
async fn find_file_ids(person: &Person, query: &str) -> Vec<FileId> {
    person.call(files_req(query)).await.unwrap().hits.into_iter().map(|h| h.file.id).collect()
}

/// Runs `search.messages` and sorts the matched IDs newest-first for order-independent checks.
async fn sorted_ids(person: &Person, query: &str) -> Vec<MessageId> {
    let mut ids = find_ids(person, query).await;
    ids.sort_by_key(|id| std::cmp::Reverse(*id));
    ids
}

/// Walks every page of `search.messages` with `page_size` and returns all hits in order.
async fn collect_all_pages(person: &Person, query: &str, sort: Sort, page_size: u16) -> Vec<MessageHit> {
    let mut all = Vec::new();
    let mut after = None;
    for _ in 0..50 {
        let page: MessagesOutput =
            person.call(Messages { query: query.into(), zone: None, sort, after, limit: Some(page_size) }).await.unwrap();
        all.extend(page.hits);
        match page.next {
            Some(cursor) => after = Some(cursor),
            None => return all,
        }
    }
    panic!("pagination didn't finish");
}

/// Walks every page of `search.files` with `page_size` and returns all hits in order.
async fn collect_all_file_pages(person: &Person, query: &str, sort: Sort, page_size: u16) -> Vec<FileHit> {
    let mut all = Vec::new();
    let mut after = None;
    for _ in 0..50 {
        let page: FilesOutput = person.call(Files { query: query.into(), zone: None, sort, after, limit: Some(page_size) }).await.unwrap();
        all.extend(page.hits);
        match page.next {
            Some(cursor) => after = Some(cursor),
            None => return all,
        }
    }
    panic!("file pagination didn't finish");
}

/// Full-text search matches prefixes, ordered phrases, exclusions, accents, non-Latin text and
/// visible link labels while ignoring mention IDs and hidden URL markup.
#[sqlx::test]
async fn words_phrases_exclusions_prefixes_accents_and_non_latin(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    let m_deploy = ada.post(general, "Deploying the quick brown fox to production").await;
    let m_draft = ada.post(general, "Deploying the quick red fox draft").await;
    let m_cafe = ada.post(general, "Met at the Café for crème brûlée").await;
    let m_tokyo = ada.post(general, "東京タワー and привет мир in Αθήνα").await;
    let m_markup = ada
        .post(general, &format!("Hey <@{}> see <#{}> <!here> <https://secret-url-token.example/xyz|release notes>", ada.member(), general))
        .await;

    // Word beginnings match across languages.
    assert_eq!(find_ids(&ada, "deploy").await, [m_draft.id, m_deploy.id]);
    assert_eq!(find_ids(&ada, "prod").await, [m_deploy.id]);

    // Quoted phrases require adjacent order; exclusions filter matches out.
    assert_eq!(find_ids(&ada, r#""quick brown fox""#).await, [m_deploy.id]);
    assert_eq!(find_ids(&ada, r#""brown quick""#).await, []);
    assert_eq!(find_ids(&ada, "deploy -draft").await, [m_deploy.id]);
    assert_eq!(find_ids(&ada, r#"deploy -"red fox""#).await, [m_deploy.id]);

    // Accents fold both ways; non-Latin scripts work including word beginnings.
    assert_eq!(find_ids(&ada, "cafe creme").await, [m_cafe.id]);
    assert_eq!(find_ids(&ada, "café brûl").await, [m_cafe.id]);
    assert_eq!(find_ids(&ada, "東京").await, [m_tokyo.id]);
    assert_eq!(find_ids(&ada, "прив").await, [m_tokyo.id]);
    assert_eq!(find_ids(&ada, "αθην").await, [m_tokyo.id]);

    // Mention IDs and labelled link URLs don't pollute search; the visible label is indexed.
    assert_eq!(find_ids(&ada, "release notes").await, [m_markup.id]);
    assert_eq!(find_ids(&ada, "secret-url-token").await, []);
    assert_eq!(find_ids(&ada, &ada.member().to_string()).await, []);
}

/// Every query filter (`from:`, `in:`, dates in caller's time zone, `has:link`, `has:reaction`,
/// `has::emoji:`, `has:file`, `is:thread`) resolves and filters accurately.
#[sqlx::test]
async fn filters_cover_author_channel_dm_dates_reactions_links_threads_and_files(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let al = ada.invite("Al", Role::Member).await;
    let alice = ada.invite("Alice", Role::Member).await;

    let general = ada.channel("general").await;
    let dev = ada.call(CreateChannel { name: "dev".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let devops = ada.call(CreateChannel { name: "devops".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    al.call(Join { channel: dev }).await.unwrap();
    alice.call(Join { channel: devops }).await.unwrap();

    let dm_al = ada.call(OpenDirect { members: vec![al.member()] }).await.unwrap().channel.id;
    let dm_alice = ada.call(OpenDirect { members: vec![alice.member()] }).await.unwrap().channel.id;

    let attached = ada.upload("status-report.txt", b"quarterly status".to_vec()).await;
    let _unshared = ada.upload("unshared-status.txt", b"not shared".to_vec()).await;

    let m_ada = ada.post(general, "status check https://example.com/status").await;
    let m_with_file = ada
        .call(Post {
            channel: general,
            text: "status with file".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![attached.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let m_al_dev = al.post(dev, "status from Al in dev").await;
    let m_alice_devops = alice.post(devops, "status from Alice in devops").await;
    let m_dm_al = ada.post(dm_al, "status direct with Al").await;
    let m_dm_alice = ada.post(dm_alice, "status direct with Alice").await;
    let m_code_url = ada.post(general, "status `https://inside-code.example`").await;

    // Reactions and threads.
    ada.call(React { message: m_ada.id, emoji: "rocket".into(), on: true }).await.unwrap();
    al.call(React { message: m_al_dev.id, emoji: "eyes".into(), on: true }).await.unwrap();
    let m_reply = al
        .call(Post {
            channel: general,
            text: "status thread reply".into(),
            thread: Some(m_ada.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // `from:me`, exact-first `from:@Al` (doesn't include Alice), prefix `from:@Ali`.
    assert_eq!(find_ids(&ada, "from:me in:#general status").await, [m_code_url.id, m_with_file.id, m_ada.id]);
    assert_eq!(find_ids(&ada, "from:@Al status").await, [m_reply.id, m_al_dev.id]);
    assert_eq!(find_ids(&ada, "from:@Ali status").await, [m_alice_devops.id]);

    // `in:#dev` exact-first (doesn't include `#devops`), `in:#devo` prefix, `in:@Al` DM exact-first.
    assert_eq!(find_ids(&ada, "in:#dev status").await, [m_al_dev.id]);
    assert_eq!(find_ids(&ada, "in:#devo status").await, [m_alice_devops.id]);
    assert_eq!(find_ids(&ada, "in:@Al status").await, [m_dm_al.id]);
    assert_eq!(find_ids(&ada, "in:@Ali status").await, [m_dm_alice.id]);

    // `has:link`, `has:reaction`, `has::emoji:`, `has:file`, `is:thread`.
    assert_eq!(find_ids(&ada, "has:link status").await, [m_ada.id]);
    assert_eq!(find_ids(&ada, "has:reaction status").await, [m_al_dev.id, m_ada.id]);
    assert_eq!(find_ids(&ada, "has::rocket: status").await, [m_ada.id]);
    assert_eq!(find_ids(&ada, "has::eyes: status").await, [m_al_dev.id]);
    assert_eq!(find_ids(&ada, "has:file status").await, [m_with_file.id]);
    assert_eq!(find_ids(&ada, "is:thread status").await, [m_reply.id, m_ada.id]);

    // Removing a reaction updates `has:reaction` / `has::emoji:`.
    ada.call(React { message: m_ada.id, emoji: "rocket".into(), on: false }).await.unwrap();
    assert_eq!(find_ids(&ada, "has::rocket: status").await, []);

    // Date filters in caller's time zone: `2026-06-01T23:30:00Z` is June 1 in UTC, June 2 in Tokyo.
    sqlx::query("update messages set created_at = '2026-06-01T23:30:00Z'::timestamptz where id = $1")
        .bind(m_ada.id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("update messages set created_at = '2026-05-20T12:00:00Z'::timestamptz where id = $1")
        .bind(m_al_dev.id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("update messages set created_at = now() - interval '1 day' where id = $1")
        .bind(m_alice_devops.id)
        .execute(&db)
        .await
        .unwrap();

    let in_zone = async |query: &str, zone: &str| -> Vec<MessageId> {
        ada.call(Messages { query: query.into(), zone: Some(zone.into()), sort: Sort::Newest, after: None, limit: None })
            .await
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.message.id)
            .collect()
    };

    assert_eq!(in_zone("on:2026-06-01 status", "UTC").await, [m_ada.id]);
    assert_eq!(in_zone("on:2026-06-02 status", "UTC").await, []);
    assert_eq!(in_zone("on:2026-06-01 status", "Asia/Tokyo").await, []);
    assert_eq!(in_zone("on:2026-06-02 status", "Asia/Tokyo").await, [m_ada.id]);
    assert_eq!(in_zone("before:2026-06-01 status", "UTC").await, [m_al_dev.id]);
    assert_eq!(in_zone("after:2026-05-20 before:2026-06-02 status", "UTC").await, [m_ada.id]);
    assert!(in_zone("on:yesterday status", "UTC").await.contains(&m_alice_devops.id));
    assert!(in_zone("on:today status", "UTC").await.contains(&m_reply.id));
    assert!(!in_zone("on:today status", "UTC").await.contains(&m_alice_devops.id));
}

/// Keyset pagination returns every match exactly once in both `Newest` and `Relevance` orders.
#[sqlx::test]
async fn pagination_has_no_duplicates_or_gaps_in_both_sort_orders(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    // Varying term frequencies give distinct relevance scores as well as ties.
    let texts =
        ["alpha one", "alpha alpha alpha two", "alpha three", "alpha alpha four", "alpha five", "alpha alpha alpha six", "alpha seven"];
    let mut posted = Vec::new();
    for text in texts {
        posted.push(ada.post(general, text).await);
    }

    // Newest first across pages of 2.
    let newest = collect_all_pages(&ada, "alpha", Sort::Newest, 2).await;
    let newest_ids: Vec<MessageId> = newest.iter().map(|h| h.message.id).collect();
    let expected_newest: Vec<MessageId> = posted.iter().rev().map(|m| m.id).collect();
    assert_eq!(newest_ids, expected_newest);

    // Relevance first across pages of 2: matches the full unpaginated order identically.
    let rel_paged = collect_all_pages(&ada, "alpha", Sort::Relevance, 2).await;
    let rel_full =
        ada.call(Messages { query: "alpha".into(), zone: None, sort: Sort::Relevance, after: None, limit: Some(50) }).await.unwrap();
    assert!(rel_full.next.is_none());
    let paged_ids: Vec<MessageId> = rel_paged.iter().map(|h| h.message.id).collect();
    let full_ids: Vec<MessageId> = rel_full.hits.iter().map(|h| h.message.id).collect();
    assert_eq!(paged_ids, full_ids);
    assert_eq!(paged_ids.len(), posted.len());
    // Messages mentioning `alpha` three times rank ahead of single-mention ones.
    assert!(paged_ids[0] == posted[5].id || paged_ids[0] == posted[1].id);
}

/// Edits update indexed text and links, deletes remove messages even when holding a thread, and
/// excerpt highlights align on UTF-8 boundaries.
#[sqlx::test]
async fn edits_deletes_and_highlights_stay_accurate(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    let msg = ada.post(general, "*Café* deploying quickly <https://example.com|the guide>").await;
    let hits = ada.call(search_req("cafe deploy")).await.unwrap().hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].channel.id, general);
    assert_eq!(hits[0].excerpt.text, "Café deploying quickly the guide");
    let highlighted: Vec<&str> = hits[0].excerpt.highlights.iter().map(|h| &hits[0].excerpt.text[h.start..h.end]).collect();
    assert_eq!(highlighted, ["Café", "deploying"]);

    // Edit replaces indexed words and link status.
    ada.call(Edit { message: msg.id, text: "switched to rust without links".into(), blocks: None }).await.unwrap();
    assert_eq!(find_ids(&ada, "cafe").await, []);
    assert_eq!(find_ids(&ada, "has:link").await, []);
    assert_eq!(find_ids(&ada, "rust").await, [msg.id]);

    // Delete removes it from search even if it holds a thread.
    let reply = ada
        .call(Post {
            channel: general,
            text: "still here".into(),
            thread: Some(msg.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    ada.call(Delete { message: msg.id }).await.unwrap();
    assert_eq!(find_ids(&ada, "rust").await, []);
    assert_eq!(find_ids(&ada, "from:me").await, [reply.id]);
}

/// `search.files` and `has:file` find shared files by name with highlights, reflect renames and
/// deletions, and never expose unshared uploads, deleted messages' files, private channels, guest
/// restrictions or other workspaces.
#[sqlx::test]
async fn file_search_finds_shared_files_by_name_and_hides_unshared_deleted_and_private(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gary = ada.invite("Gary", Role::Guest).await;
    let outsider = Person::founder(&address, "Zoe").await;

    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "secret-files".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let guest_room =
        ada.call(CreateChannel { name: "guest-files".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let other_general = outsider.channel("general").await;
    sqlx::query("insert into channel_members (channel_id, member_id) values ($1, $2)")
        .bind(guest_room)
        .bind(gary.member())
        .execute(&db)
        .await
        .unwrap();

    let f_final = ada.upload("Q1_budget-final.txt", b"final numbers".to_vec()).await;
    let f_draft = ada.upload("budget_draft.txt", b"draft numbers".to_vec()).await;
    let f_cafe = ada.upload("Café_budget.txt", b"accented".to_vec()).await;
    let f_unshared = ada.upload("unshared_budget.txt", b"never shared".to_vec()).await;
    let f_secret = ada.upload("secret_budget.txt", b"confidential".to_vec()).await;
    let f_guest = ada.upload("guest_budget.txt", b"for guest".to_vec()).await;
    let f_other = outsider.upload("outsider_budget.txt", b"other workspace".to_vec()).await;

    let share = async |who: &Person, channel: ChannelId, text: &str, file: FileId| {
        who.call(Post {
            channel,
            text: text.into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![file],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap()
    };

    // File attached to an empty-text message is still found by `has:file` and `search.files`.
    let m_final = share(&ada, general, "", f_final.id).await;
    let m_draft = share(&ada, general, "draft attached", f_draft.id).await;
    let _m_cafe = share(&ada, general, "cafe notes", f_cafe.id).await;
    let _m_secret = share(&ada, secret, "secret file", f_secret.id).await;
    let _m_guest = share(&ada, guest_room, "guest file", f_guest.id).await;
    let _m_other = share(&outsider, other_general, "other file", f_other.id).await;

    // `has:file` finds messages with files, including empty-text ones.
    let general_with_files = find_ids(&bob, "in:#general has:file").await;
    assert!(general_with_files.contains(&m_final.id) && general_with_files.contains(&m_draft.id));

    // `search.files` finds shared files by prefix, phrase, exclusion and accent, with highlights.
    let q1_hits = bob.call(files_req(r#""q1 budget""#)).await.unwrap().hits;
    assert_eq!(q1_hits.len(), 1);
    assert_eq!((q1_hits[0].file.id, q1_hits[0].channel.id, q1_hits[0].message), (f_final.id, general, m_final.id));
    let marked: Vec<&str> = q1_hits[0].excerpt.highlights.iter().map(|h| &q1_hits[0].excerpt.text[h.start..h.end]).collect();
    assert_eq!(marked, ["Q1_budget"]);

    assert_eq!(find_file_ids(&bob, "cafe").await, [f_cafe.id]);
    assert!(!find_file_ids(&bob, "budg -draft").await.contains(&f_draft.id));

    // Unshared uploads never appear (even to the uploader), nor do private channels or other workspaces.
    let ada_budget = find_file_ids(&ada, "budget").await;
    assert!(!ada_budget.contains(&f_unshared.id));
    assert!(!ada_budget.contains(&f_other.id));
    assert!(ada_budget.contains(&f_secret.id));

    let bob_budget = find_file_ids(&bob, "budget").await;
    assert!(!bob_budget.contains(&f_unshared.id));
    assert!(!bob_budget.contains(&f_secret.id));
    assert!(!bob_budget.contains(&f_other.id));
    assert_eq!(find_file_ids(&bob, "in:#secret-files budget").await, []);

    // Guest Gary sees only the file shared in `#guest-files`.
    assert_eq!(find_file_ids(&gary, "budget").await, [f_guest.id]);
    assert_eq!(find_file_ids(&gary, "in:#general budget").await, []);

    // Outsider sees only their own workspace's file.
    assert_eq!(find_file_ids(&outsider, "budget").await, [f_other.id]);

    // Pagination across `search.files` has no duplicates or gaps in both sort orders.
    let mut expected_newest = vec![f_final.id, f_draft.id, f_cafe.id, f_guest.id];
    expected_newest.sort_by_key(|id| std::cmp::Reverse(*id));
    let paged = collect_all_file_pages(&bob, "budget", Sort::Newest, 2).await;
    let paged_ids: Vec<FileId> = paged.iter().map(|h| h.file.id).collect();
    assert_eq!(paged_ids, expected_newest);

    let rel_paged = collect_all_file_pages(&bob, "budget", Sort::Relevance, 2).await;
    let rel_full =
        bob.call(Files { query: "budget".into(), zone: None, sort: Sort::Relevance, after: None, limit: Some(50) }).await.unwrap();
    assert!(rel_full.next.is_none());
    assert_eq!(rel_paged.iter().map(|h| h.file.id).collect::<Vec<_>>(), rel_full.hits.iter().map(|h| h.file.id).collect::<Vec<_>>());

    // Renaming a file updates search immediately.
    ada.call(RenameFile { file: f_draft.id, name: "roadmap_renamed.txt".into() }).await.unwrap();
    assert_eq!(find_file_ids(&bob, "roadmap").await, [f_draft.id]);
    assert!(!find_file_ids(&bob, "draft").await.contains(&f_draft.id));

    // Deleting a message removes both the message and its attached file from search.
    ada.call(Delete { message: m_final.id }).await.unwrap();
    assert!(!find_ids(&ada, "in:#general has:file").await.contains(&m_final.id));
    assert_eq!(find_file_ids(&ada, r#""q1 budget""#).await, []);

    // Deleting a file removes it from `search.files` and `has:file`.
    ada.call(DeleteFile { file: f_draft.id }).await.unwrap();
    assert_eq!(find_file_ids(&ada, "roadmap").await, []);
    assert!(!find_ids(&ada, "in:#general has:file").await.contains(&m_draft.id));
}

/// Private channels, other people's DMs, guests and other workspaces never leak via results,
/// filters, mention excerpts or cursors.
#[sqlx::test]
async fn permissions_never_leak_across_private_channels_dms_guests_or_workspaces(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let gary = ada.invite("Gary", Role::Guest).await;
    let outsider = Person::founder(&address, "Zoe").await;

    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "secret-plans".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let guest_room =
        ada.call(CreateChannel { name: "guest-room".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let open_unjoined =
        ada.call(CreateChannel { name: "open-unjoined".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let other_general = outsider.channel("general").await;

    // Add Bob and Gary to `guest-room`, and open DMs between Ada+Gary and Ada+Cleo.
    bob.call(Join { channel: guest_room }).await.unwrap();
    sqlx::query("insert into channel_members (channel_id, member_id) values ($1, $2)")
        .bind(guest_room)
        .bind(gary.member())
        .execute(&db)
        .await
        .unwrap();
    let dm_ada_gary = ada.call(OpenDirect { members: vec![gary.member()] }).await.unwrap().channel.id;
    let dm_ada_cleo = ada.call(OpenDirect { members: vec![cleo.member()] }).await.unwrap().channel.id;

    let m_general = ada.post(general, &format!("orchid public mention <#{secret}>")).await;
    let m_open = ada.post(open_unjoined, "orchid in unjoined public").await;
    let m_secret = ada.post(secret, "orchid confidential secret").await;
    let m_dm_cleo = ada.post(dm_ada_cleo, "orchid private dm").await;
    let m_dm_gary = ada.post(dm_ada_gary, "orchid shared with guest").await;
    let m_guest_room = bob.post(guest_room, "orchid in guest room").await;
    let _m_other = outsider.post(other_general, "orchid in another workspace").await;

    // Ada sees all 6 messages in her workspace (every channel she's in or public).
    let ada_hits = find_ids(&ada, "orchid").await;
    assert_eq!(ada_hits.len(), 6);
    assert!(ada_hits.contains(&m_secret.id));
    assert!(ada_hits.contains(&m_dm_cleo.id));

    // Bob (regular member) sees public channels (even unjoined), never secret or Ada's DMs or other workspace.
    let bob_hits = sorted_ids(&bob, "orchid").await;
    assert_eq!(bob_hits, [m_guest_room.id, m_open.id, m_general.id]);
    assert_eq!(find_ids(&bob, "in:#secret-plans orchid").await, []);
    assert_eq!(find_ids(&bob, "in:#secret").await, []);
    assert_eq!(find_ids(&bob, "in:@Cleo orchid").await, []);
    assert_eq!(find_ids(&bob, "confidential").await, []);

    // Excerpt for Bob must not leak the private channel's name referenced by `<#secret>`.
    let bob_general_hit = bob.call(search_req("orchid public")).await.unwrap().hits.remove(0);
    assert!(!bob_general_hit.excerpt.text.contains("secret-plans"), "leaked private channel name: {}", bob_general_hit.excerpt.text);

    // Gary (guest) sees ONLY `#guest-room` and his DM with Ada — never `#general`, `#open-unjoined`, `#secret-plans`, or Cleo.
    assert_eq!(sorted_ids(&gary, "orchid").await, [m_guest_room.id, m_dm_gary.id]);
    assert_eq!(find_ids(&gary, "in:#guest-room orchid").await, [m_guest_room.id]);
    assert_eq!(find_ids(&gary, "in:#general orchid").await, []);
    assert_eq!(find_ids(&gary, "in:#open-unjoined orchid").await, []);
    assert_eq!(find_ids(&gary, "from:@Cleo orchid").await, []);
    assert_eq!(find_ids(&gary, "in:@Cleo orchid").await, []);
    assert_eq!(find_ids(&gary, "from:@Ada orchid").await, [m_dm_gary.id]);

    // Gary's quick switcher shows only `#guest-room` and the people he shares a channel with (Ada, Bob, himself), never Cleo or `#general`.
    let gary_quick = gary.call(Quick { text: "".into(), limit: Some(25) }).await.unwrap();
    assert_eq!(gary_quick.channels.iter().map(|c| c.channel.id).collect::<Vec<_>>(), [guest_room]);
    let gary_peers: Vec<_> = gary_quick.members.iter().map(|m| m.id).collect();
    assert_eq!(gary_peers.len(), 3);
    assert!(gary_peers.contains(&ada.member()) && gary_peers.contains(&bob.member()) && gary_peers.contains(&gary.member()));
    assert!(!gary_peers.contains(&cleo.member()));

    // Outsider in another workspace sees only their own workspace's message.
    assert_eq!(find_ids(&outsider, "orchid").await.len(), 1);
    assert!(!find_ids(&outsider, "orchid").await.contains(&m_general.id));

    // Passing Ada's cursor (which points right before her private messages) to Bob or Gary never leaks.
    let ada_page1 =
        ada.call(Messages { query: "orchid".into(), zone: None, sort: Sort::Newest, after: None, limit: Some(1) }).await.unwrap();
    let stolen_cursor = ada_page1.next.unwrap();
    let bob_with_stolen = bob
        .call(Messages { query: "orchid".into(), zone: None, sort: Sort::Newest, after: Some(stolen_cursor.clone()), limit: Some(10) })
        .await
        .unwrap();
    assert!(bob_with_stolen.hits.iter().all(|h| h.message.id != m_secret.id && h.message.id != m_dm_cleo.id));
    let gary_with_stolen = gary
        .call(Messages { query: "orchid".into(), zone: None, sort: Sort::Newest, after: Some(stolen_cursor), limit: Some(10) })
        .await
        .unwrap();
    assert!(gary_with_stolen.hits.iter().all(|h| h.message.id == m_dm_gary.id || h.message.id == m_guest_room.id));
}

/// Overlong, too-broad, punctuation-only, null-byte, bad-zone and bad-cursor queries are rejected
/// or return empty cleanly without failing in Postgres.
#[sqlx::test]
async fn hostile_queries_are_bounded_or_return_empty_cleanly(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    ada.post(general, "ordinary message").await;

    // Empty and punctuation-only queries return empty without error.
    assert_eq!(find_ids(&ada, "").await, []);
    assert_eq!(find_ids(&ada, "   ").await, []);
    assert_eq!(find_ids(&ada, "!!! &&& ||| ::: ''' \\\\\\ ()").await, []);
    assert_eq!(find_ids(&ada, r#""!!!" -!!!"#).await, []);
    assert_eq!(find_file_ids(&ada, "!!! &&&").await, []);

    // Limits on length, terms, filters, timezone and cursor.
    assert_eq!(ada.refused(search_req(&"a".repeat(MAX_QUERY + 1))).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(search_req(&"w ".repeat(MAX_TERMS + 1))).await, ErrorCode::Invalid);
    let too_many_filters: String = (0..=MAX_FILTERS).map(|i| format!("from:@u{i} ")).collect();
    assert_eq!(ada.refused(search_req(&too_many_filters)).await, ErrorCode::Invalid);
    assert_eq!(
        ada.refused(Messages { query: "ordinary".into(), zone: Some("Mars/Olympus".into()), sort: Sort::Newest, after: None, limit: None })
            .await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(Messages { query: "ordinary".into(), zone: None, sort: Sort::Newest, after: Some("bad-cursor".into()), limit: None })
            .await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(Files { query: "ordinary".into(), zone: None, sort: Sort::Newest, after: Some("bad-cursor".into()), limit: None })
            .await,
        ErrorCode::Invalid
    );
    assert_eq!(ada.refused(Quick { text: "x".repeat(MAX_QUERY + 1), limit: None }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(search_req("hello\0world")).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(files_req("file\0name")).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(Quick { text: "ada\0".into(), limit: None }).await, ErrorCode::Invalid);
}

/// Quick switcher ranks exact, prefix, word prefix and trigram similarity in order, lifts joined
/// channels above unjoined ones, omits deactivated people and confines guests to shared peers.
#[sqlx::test]
async fn quick_switcher_ranks_matches_and_respects_membership_guests_and_deactivation(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada Lovelace").await;
    let bob = ada.invite("Bob Design", Role::Member).await;
    let elodie = ada.invite("Élodie Beaumont", Role::Member).await;
    let desi = ada.invite("Desi Patel", Role::Member).await;
    let ex = ada.invite("Design Former", Role::Member).await;
    let gary = ada.invite("Gary Guest", Role::Guest).await;
    let outsider = Person::founder(&address, "Design Outsider").await;

    // Deactivate `ex`.
    sqlx::query("update members set deactivated_at = now() where id = $1").bind(ex.member()).execute(&db).await.unwrap();
    let exact_person = ada.invite("Design", Role::Member).await;
    let typo_person = ada.invite("Desgn Team", Role::Member).await;
    let _ = (exact_person.member(), typo_person.member(), outsider.member());

    // Channels: exact (`design`), prefix joined (`design-crit`), prefix unjoined (`design-alpha`),
    // word prefix (`eng-design`), trigram similarity (`desgn-ops`), private (`design-secret`).
    let mk = async |who: &Person, name: &str, private: bool| -> ChannelId {
        who.call(CreateChannel { name: name.into(), purpose: String::new(), private }).await.unwrap().channel.id
    };
    let c_exact = mk(&ada, "design", false).await;
    let c_prefix_unjoined = mk(&ada, "design-alpha", false).await;
    let c_prefix_joined = mk(&ada, "design-crit", false).await;
    let c_word = mk(&ada, "eng-design", false).await;
    let c_typo = mk(&ada, "desgn-ops", false).await;
    let c_secret = mk(&ada, "design-secret", true).await;
    let _ = (c_exact, c_prefix_unjoined, c_word, c_typo, c_secret);

    // Bob joins only `design-crit` (so `design-crit` is joined, `design-alpha` is not; `design-secret` is hidden).
    bob.call(Join { channel: c_prefix_joined }).await.unwrap();

    let res = bob.call(Quick { text: "design".into(), limit: Some(10) }).await.unwrap();
    let chan_names: Vec<&str> = res.channels.iter().map(|c| c.channel.name.as_str()).collect();
    // Exact -> prefix (joined before unjoined!) -> word prefix -> trigram similarity; no private channel.
    assert_eq!(chan_names, ["design", "design-crit", "design-alpha", "eng-design", "desgn-ops"]);
    assert!(res.channels[1].joined && !res.channels[2].joined);

    // Members: exact -> prefix -> word prefix -> trigram similarity; deactivated and outsider omitted.
    let member_names: Vec<&str> = res.members.iter().map(|m| m.full_name.as_str()).collect();
    assert!(!member_names.contains(&"Design Former"));
    assert!(!member_names.contains(&"Design Outsider"));
    let pos = |name: &str| member_names.iter().position(|&n| n == name).unwrap_or_else(|| panic!("{name} missing from {member_names:?}"));
    assert!(pos("Design") < pos("Bob Design"), "exact beats word prefix: {member_names:?}");
    assert!(pos("Bob Design") < pos("Desgn Team"), "word prefix beats trigram: {member_names:?}");

    // Prefix & accent folding on names (`elod` finds `Élodie Beaumont`, `desi` finds `Desi Patel`).
    let accent = bob.call(Quick { text: "elod".into(), limit: Some(5) }).await.unwrap();
    assert_eq!(accent.members.iter().map(|m| m.id).collect::<Vec<_>>(), [elodie.member()]);
    let prefix = bob.call(Quick { text: "@desi".into(), limit: Some(10) }).await.unwrap();
    assert!(prefix.members.iter().any(|m| m.id == desi.member()));

    // Guest Gary shares only a DM with Ada: sees no public/private channels and ONLY Ada and himself.
    ada.call(OpenDirect { members: vec![gary.member()] }).await.unwrap();
    let gary_res = gary.call(Quick { text: "".into(), limit: Some(25) }).await.unwrap();
    assert!(gary_res.channels.is_empty());
    let gary_member_ids: Vec<_> = gary_res.members.iter().map(|m| m.id).collect();
    assert_eq!(gary_member_ids.len(), 2);
    assert!(gary_member_ids.contains(&ada.member()) && gary_member_ids.contains(&gary.member()));
    assert!(!gary_member_ids.contains(&bob.member()));

    let gary_search = gary.call(Quick { text: "design".into(), limit: Some(10) }).await.unwrap();
    assert!(gary_search.channels.is_empty());
    assert!(gary_search.members.is_empty());
}

/// File-name search applies the same separator splitting (`-`, `_`, `.`) to queries, phrases,
/// exclusions and excerpt highlights as `files.name_tsv`.
#[sqlx::test]
async fn file_search_handles_separators_in_queries_and_highlights(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    let f_report = ada.upload("report_v2.pdf", b"%PDF-1.4 report".to_vec()).await;
    let f_budget_2026 = ada.upload("Q1_budget-final-2026.pdf", b"%PDF-1.4 q1".to_vec()).await;
    let f_budget_other = ada.upload("2026_budget-final.pdf", b"%PDF-1.4 other".to_vec()).await;
    let f_notes_draft = ada.upload("notes-draft.txt", b"draft notes".to_vec()).await;

    for file in [&f_report, &f_budget_2026, &f_budget_other, &f_notes_draft] {
        ada.call(Post {
            channel: general,
            text: String::new(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    }

    let report_hits = ada.call(files_req("report_v2.pdf")).await.unwrap().hits;
    assert_eq!(report_hits.len(), 1);
    assert_eq!(report_hits[0].file.id, f_report.id);
    let report_marks: Vec<&str> = report_hits[0].excerpt.highlights.iter().map(|h| &report_hits[0].excerpt.text[h.start..h.end]).collect();
    assert_eq!(report_marks, ["report", "v2", "pdf"]);

    let budget_hits = ada.call(files_req("budget-final")).await.unwrap().hits;
    let budget_ids: Vec<FileId> = budget_hits.iter().map(|h| h.file.id).collect();
    assert_eq!(budget_ids.len(), 2);
    assert!(budget_ids.contains(&f_budget_2026.id) && budget_ids.contains(&f_budget_other.id));
    let q1_hit = budget_hits.iter().find(|h| h.file.id == f_budget_2026.id).unwrap();
    let q1_marks: Vec<&str> = q1_hit.excerpt.highlights.iter().map(|h| &q1_hit.excerpt.text[h.start..h.end]).collect();
    assert_eq!(q1_marks, ["budget", "final"]);

    let phrase_hits = ada.call(files_req(r#""budget-final 2026""#)).await.unwrap().hits;
    assert_eq!(phrase_hits.len(), 1);
    assert_eq!(phrase_hits[0].file.id, f_budget_2026.id);
    let phrase_marks: Vec<&str> = phrase_hits[0].excerpt.highlights.iter().map(|h| &phrase_hits[0].excerpt.text[h.start..h.end]).collect();
    assert_eq!(phrase_marks, ["budget-final-2026"]);

    assert_eq!(find_file_ids(&ada, "notes -draft").await, []);
    assert_eq!(find_file_ids(&ada, "txt -notes-draft").await, []);
    assert_eq!(find_file_ids(&ada, "budget -q1").await, [f_budget_other.id]);
}

/// With more than 40 prefix or similarity matches, a joined channel late in the alphabet and the
/// highest-similarity match are never displaced by earlier candidates.
#[sqlx::test]
async fn quick_switcher_keeps_late_joined_channel_and_highest_similarity_past_forty_matches(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let mut late_joined = None;
    for i in 1..=45 {
        let name = format!("proj-{i:02}");
        let created = ada.call(CreateChannel { name, purpose: String::new(), private: false }).await.unwrap().channel.id;
        if i == 45 {
            late_joined = Some(created);
        }
    }
    bob.call(Join { channel: late_joined.unwrap() }).await.unwrap();

    let prefix_res = bob.call(Quick { text: "proj".into(), limit: Some(10) }).await.unwrap();
    let prefix_names: Vec<&str> = prefix_res.channels.iter().map(|c| c.channel.name.as_str()).collect();
    assert_eq!(
        prefix_names,
        ["proj-45", "proj-01", "proj-02", "proj-03", "proj-04", "proj-05", "proj-06", "proj-07", "proj-08", "proj-09"]
    );
    assert!(prefix_res.channels[0].joined);
    assert!(prefix_res.channels[1..].iter().all(|c| !c.joined));

    // Create 42 moderate-similarity channels early in the alphabet and 1 closer match late in the alphabet.
    for i in 1..=42 {
        let name = format!("aa-{i:02}-zephyxx");
        ada.call(CreateChannel { name, purpose: String::new(), private: false }).await.unwrap();
    }
    ada.call(CreateChannel { name: "zz-zephyr".into(), purpose: String::new(), private: false }).await.unwrap();

    let sim_res = bob.call(Quick { text: "zephyrs".into(), limit: Some(5) }).await.unwrap();
    assert_eq!(sim_res.channels[0].channel.name, "zz-zephyr");
}

/// The SQL `has_link` backfill helper agrees with `rivet_core::markup::has_link` on links, unsafe
/// schemes, inline backticks and fenced code blocks.
#[sqlx::test]
async fn has_link_backfill_matches_markup_rules(db: PgPool) {
    let cases = [
        "see https://example.com/docs",
        "see http://example.com/path",
        "<mailto:ada@example.com|Ada>",
        "<https://example.com/a|the guide>",
        "`https://example.com`",
        "```\nhttps://example.com\n```",
        "```rust\nlet url = \"https://example.com\";\n```",
        "```https://example.com```",
        "```\nhttps://unclosed.example",
        "```\nhttps://a.example\n```\nreal https://b.example\n```\nhttps://c.example\n```",
        "`code` and https://real.example",
        "`unclosed https://real.example",
        "<javascript:alert(1)|click>",
        "<file:///etc/passwd>",
        "foohttps://not-a-boundary.example",
        "mailto:ada@example.com",
        "> quoted https://example.com",
        "plain text without any links",
    ];
    for sample in cases {
        let sql_found: bool = sqlx::query_scalar("select message_text_has_link($1)").bind(sample).fetch_one(&db).await.unwrap();
        assert_eq!(sql_found, markup::has_link(sample), "SQL backfill disagreed with markup::has_link on {sample:?}");
    }
}

/// A statement timeout inside a shared helper (`messages::fetch_many`) returns the friendly search
/// timeout error and leaves the snapshot transaction and connection pool clean.
#[sqlx::test]
async fn search_timeout_returns_friendly_error_and_leaves_pool_clean(db: PgPool) {
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        search_timeout: Duration::from_millis(50),
        ..AppOptions::default()
    };
    let address = serve_with(db.clone(), Bus::local(), options).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let msg = ada.post(general, "ordinary timeout target").await;

    // `find_message_ids` reads only `messages` and `channels`, whereas `messages::fetch_many` reads
    // `message_view` which queries `reactions`; locking `reactions` deterministically triggers a
    // 50 ms statement timeout inside `messages::fetch_many`.
    let mut blocker = db.begin().await.unwrap();
    sqlx::query("lock table reactions in access exclusive mode").execute(&mut *blocker).await.unwrap();

    let err = ada.call(search_req("ordinary")).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert!(err.message.contains("took too long"), "unexpected error message: {}", err.message);

    blocker.rollback().await.unwrap();
    assert_eq!(find_ids(&ada, "ordinary").await, [msg.id]);
}

/// `search.files` includes the carrying message's `thread` root and `seq` in both relevance and
/// newest sort orders so clients can jump directly to older channel messages and thread replies.
#[sqlx::test]
async fn file_search_returns_message_thread_and_sequence(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    let root = ada.post(general, "thread root for files").await;
    let top_file = ada.upload("schematic-top.pdf", b"top".to_vec()).await;
    let reply_file = ada.upload("schematic-reply.pdf", b"reply".to_vec()).await;

    let top_msg = ada
        .call(Post {
            channel: general,
            text: "top".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![top_file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let reply_msg = ada
        .call(Post {
            channel: general,
            text: "reply".into(),
            thread: Some(root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![reply_file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    for sort in [Sort::Relevance, Sort::Newest] {
        let hits = ada.call(Files { query: "schematic".into(), zone: None, sort, after: None, limit: Some(10) }).await.unwrap().hits;
        let top_hit = hits.iter().find(|h| h.file.id == top_file.id).expect("top file hit");
        assert_eq!((top_hit.message, top_hit.thread, top_hit.seq), (top_msg.id, None, Some(top_msg.seq)));

        let reply_hit = hits.iter().find(|h| h.file.id == reply_file.id).expect("reply file hit");
        assert_eq!((reply_hit.message, reply_hit.thread, reply_hit.seq), (reply_msg.id, Some(root.id), Some(reply_msg.seq)));
    }
}
