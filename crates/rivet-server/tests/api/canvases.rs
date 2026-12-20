//! Collaborative canvases: access control, guests, workspace isolation, live editing,
//! convergence, late and repeated sends, catch-up and compaction, history and restore,
//! hidden embeds, comments, search, limits, and multi-server sync.

use std::env;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use rivet_core::admin::SetRole;
use rivet_core::apps::{BotScope, Create as CreateApp, CreateToken};
use rivet_core::canvas::{
    Apply, BlockKind, CanvasAccess, CanvasClientFrame, CanvasCursor, CanvasServerFrame, CommentAdd, CommentResolve, Comments, Create,
    Delete, Duplicate, EmbedTarget, Get, GetForChannel, GetVersion, HiddenEmbedKind, List, MAX_BLOCK_TEXT, MAX_COMMENT_TEXT,
    MAX_OPS_PER_BATCH, MAX_TITLE, NewBlock, Rename, ResolveEmbeds, ResolvedEmbed, RestoreVersion, SaveVersion, Share, ShareAccess,
    ShareTarget, Sync as CanvasSync, SyncOutput, Versions,
};
use rivet_core::canvas_crdt::{CanvasOp, CanvasState, CharId, CharRange, PositionKey, Stamp};
use rivet_core::channel::{Archive, Create as CreateChannel, Invite as InviteChannel, Join, OpenDirect, Remove as RemoveMember};
use rivet_core::event::ServerFrame;
use rivet_core::message::Post;
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::search::{Canvases as SearchCanvases, Sort};
use rivet_core::workspace::Role;
use rivet_core::{CanvasBlockId, CanvasId, CanvasSeq, ErrorCode, Event, MemberId};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

use crate::harness::{PATIENCE, Person, serve, serve_temp, serve_with, wait_for_xact_lock_waiter};

/// Open WebSocket handle to `/canvases/{id}/live` for one test user.
#[derive(Debug)]
struct LiveCanvas {
    /// Underlying WebSocket stream.
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl LiveCanvas {
    /// Connects to `/canvases/{id}/live` with `person`'s auth and workspace headers.
    async fn open(person: &Person, canvas: CanvasId) -> Result<Self, u16> {
        let mut req = format!("ws://{}/canvases/{canvas}/live", person.address).into_client_request().unwrap();
        let headers = req.headers_mut();
        headers.insert("authorization", format!("Bearer {}", person.token.as_ref().unwrap().expose()).parse().unwrap());
        headers.insert(WORKSPACE_HEADER, person.workspace.as_ref().unwrap().workspace.id.to_string().parse().unwrap());
        match tokio_tungstenite::connect_async(req).await {
            Ok((socket, _)) => Ok(Self { socket }),
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Err(resp.status().as_u16()),
            Err(_) => panic!("Unexpected live canvas connection error."),
        }
    }

    /// Connects, sends `Hello { since }`, and returns the socket plus the `Ready` tuple.
    async fn connect(person: &Person, canvas: CanvasId, since: CanvasSeq) -> (Self, CanvasSeq, CanvasAccess, Vec<MemberId>) {
        let mut live = Self::open(person, canvas).await.expect("live canvas open should succeed");
        live.send(&CanvasClientFrame::Hello { since }).await;
        loop {
            match live.next().await {
                CanvasServerFrame::Ready { seq, access, viewers } => return (live, seq, access, viewers),
                CanvasServerFrame::Ops { .. } | CanvasServerFrame::Reload { .. } => {}
                _ => panic!("Expected Ready while connecting."),
            }
        }
    }

    /// Sends one [`CanvasClientFrame`] as JSON text.
    async fn send(&mut self, frame: &CanvasClientFrame) {
        self.socket.send(Frame::text(serde_json::to_string(frame).unwrap())).await.unwrap();
    }

    /// Receives the next [`CanvasServerFrame`] within [`PATIENCE`].
    async fn next(&mut self) -> CanvasServerFrame {
        loop {
            let item = timeout(PATIENCE, self.socket.next()).await.expect("a canvas frame should have arrived");
            match item.expect("canvas socket closed unexpectedly").unwrap() {
                Frame::Text(text) => return serde_json::from_str(&text).unwrap(),
                Frame::Ping(_) | Frame::Pong(_) => {}
                _ => panic!("Unexpected WebSocket frame."),
            }
        }
    }

    /// Closes the live socket cleanly.
    async fn close(mut self) {
        let _ = self.socket.close(None).await;
    }
}

/// Builds a simple paragraph creation op at `pos` with `clock` and `replica`.
fn create_para_op(block: CanvasBlockId, pos: PositionKey, clock: u64, replica: Uuid) -> CanvasOp {
    CanvasOp::CreateBlock {
        block,
        kind: BlockKind::Paragraph,
        position: pos,
        stamp: Stamp::new(clock, replica),
        checked: false,
        language: None,
        embed: None,
    }
}

/// Verifies channel canvases (public, private, DM), standalone sharing, guests, another workspace,
/// archived channels, rename, duplicate, list paging, full-text search, and bot refusal.
#[sqlx::test]
async fn access_control_guests_workspaces_lifecycle_and_search(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Admin).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&address, "Other").await;

    let general = ada.channel("general").await;
    let public_open =
        ada.call(CreateChannel { name: "open-docs".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let dm = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;

    // 1. Channel canvases: one main canvas per channel (also DMs); duplicate creation conflicts.
    let pub_canvas = ada
        .call(Create {
            channel: Some(public_open),
            title: "Open Runbook".into(),
            blocks: vec![NewBlock { kind: BlockKind::Paragraph, text: "Deploy checklist for Rivet.".into(), ..NewBlock::default() }],
        })
        .await
        .unwrap();
    assert_eq!(ada.refused(Create { channel: Some(public_open), title: "Second".into(), blocks: vec![] }).await, ErrorCode::Conflict);
    assert_eq!(ada.call(GetForChannel { channel: public_open }).await.unwrap().unwrap().canvas.id, pub_canvas.canvas.id);

    // DM main canvas works for both participants and answers NotFound to non-participants.
    let dm_canvas = ada.call(Create { channel: Some(dm), title: "1:1 Notes".into(), blocks: vec![] }).await.unwrap();
    assert_eq!(bob.call(GetForChannel { channel: dm }).await.unwrap().unwrap().canvas.id, dm_canvas.canvas.id);
    assert_eq!(carol.refused(Get { canvas: dm_canvas.canvas.id }).await, ErrorCode::NotFound);

    // Unjoined regular member can view public channel canvas, but cannot edit until joining.
    let bob_view = bob.call(Get { canvas: pub_canvas.canvas.id }).await.unwrap();
    assert_eq!(bob_view.access, CanvasAccess::View);
    assert_eq!(bob.refused(Rename { canvas: pub_canvas.canvas.id, title: "Nope".into() }).await, ErrorCode::Forbidden);
    bob.call(Join { channel: public_open }).await.unwrap();
    assert_eq!(bob.call(Get { canvas: pub_canvas.canvas.id }).await.unwrap().access, CanvasAccess::Edit);
    bob.call(Rename { canvas: pub_canvas.canvas.id, title: "Team Runbook".into() }).await.unwrap();

    // Private channel canvas: non-member and guest get NotFound; member sees and edits it.
    let secret_canvas = ada
        .call(Create {
            channel: Some(secret),
            title: "Secret Strategy".into(),
            blocks: vec![NewBlock { kind: BlockKind::Heading1, text: "Top secret roadmap".into(), ..NewBlock::default() }],
        })
        .await
        .unwrap();
    assert_eq!(bob.refused(Get { canvas: secret_canvas.canvas.id }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(GetForChannel { channel: secret }).await, ErrorCode::NotFound);
    assert_eq!(guest.refused(Get { canvas: pub_canvas.canvas.id }).await, ErrorCode::NotFound);
    assert_eq!(guest.refused(Get { canvas: secret_canvas.canvas.id }).await, ErrorCode::NotFound);
    // Invite guest into `secret`: now guest can see and edit `secret`'s canvas, still not `public_open`.
    ada.call(InviteChannel { channel: secret, members: vec![guest.member()] }).await.unwrap();
    assert_eq!(guest.call(Get { canvas: secret_canvas.canvas.id }).await.unwrap().access, CanvasAccess::Edit);
    assert_eq!(guest.refused(Get { canvas: pub_canvas.canvas.id }).await, ErrorCode::NotFound);

    // Another workspace gets NotFound on every canvas call and 404 on live WebSocket.
    assert_eq!(outsider.refused(Get { canvas: pub_canvas.canvas.id }).await, ErrorCode::NotFound);
    assert_eq!(LiveCanvas::open(&outsider, pub_canvas.canvas.id).await.unwrap_err(), 404);

    // 2. Standalone canvas: private to owner (even workspace admin gets NotFound) until shared.
    let solo = ada
        .call(Create {
            channel: None,
            title: "Quarterly Architecture".into(),
            blocks: vec![NewBlock { kind: BlockKind::Paragraph, text: "Distributed CRDT design notes.".into(), ..NewBlock::default() }],
        })
        .await
        .unwrap();
    assert_eq!(solo.access, CanvasAccess::Manage);
    assert_eq!(bob.refused(Get { canvas: solo.canvas.id }).await, ErrorCode::NotFound);
    assert_eq!(carol.refused(Get { canvas: solo.canvas.id }).await, ErrorCode::NotFound);
    assert_eq!(guest.refused(Get { canvas: solo.canvas.id }).await, ErrorCode::NotFound);

    // Channel canvas cannot be shared via `canvases.share`.
    assert_eq!(
        ada.refused(Share {
            canvas: pub_canvas.canvas.id,
            target: ShareTarget::Member { member: carol.member() },
            access: Some(ShareAccess::View),
        })
        .await,
        ErrorCode::Invalid
    );

    // Share standalone with Bob (view) and with guest (edit).
    ada.call(Share { canvas: solo.canvas.id, target: ShareTarget::Member { member: bob.member() }, access: Some(ShareAccess::View) })
        .await
        .unwrap();
    ada.call(Share { canvas: solo.canvas.id, target: ShareTarget::Member { member: guest.member() }, access: Some(ShareAccess::Edit) })
        .await
        .unwrap();
    assert_eq!(bob.call(Get { canvas: solo.canvas.id }).await.unwrap().access, CanvasAccess::View);
    assert_eq!(bob.refused(Rename { canvas: solo.canvas.id, title: "Hacked".into() }).await, ErrorCode::Forbidden);
    assert_eq!(guest.call(Get { canvas: solo.canvas.id }).await.unwrap().access, CanvasAccess::Edit);
    assert_eq!(carol.refused(Get { canvas: solo.canvas.id }).await, ErrorCode::NotFound);

    // Share standalone with `#general` as edit: Carol (joined) gets edit; guest (not in #general) still has direct edit.
    ada.call(Share { canvas: solo.canvas.id, target: ShareTarget::Channel { channel: general }, access: Some(ShareAccess::Edit) })
        .await
        .unwrap();
    assert_eq!(carol.call(Get { canvas: solo.canvas.id }).await.unwrap().access, CanvasAccess::Edit);

    let mut gateway = bob.listen().await;
    ada.call(Share { canvas: solo.canvas.id, target: ShareTarget::Member { member: bob.member() }, access: None }).await.unwrap();
    assert!(matches!(gateway.event().await.1, Event::CanvasAccessChanged {canvas} if canvas == solo.canvas.id));
    assert_eq!(bob.call(Get { canvas: solo.canvas.id }).await.unwrap().access, CanvasAccess::Edit);
    gateway.close().await;
    let mut owner_gateway = ada.listen().await;
    ada.call(Share { canvas: solo.canvas.id, target: ShareTarget::Channel { channel: general }, access: None }).await.unwrap();
    assert!(matches!(owner_gateway.event().await.1, Event::CanvasAccessChanged { canvas } if canvas == solo.canvas.id));
    assert_eq!(ada.call(Get { canvas: solo.canvas.id }).await.unwrap().access, CanvasAccess::Manage);
    assert_eq!(guest.call(Get { canvas: solo.canvas.id }).await.unwrap().access, CanvasAccess::Edit);
    assert_eq!(bob.refused(Get { canvas: solo.canvas.id }).await, ErrorCode::NotFound);
    owner_gateway.close().await;
    ada.call(Share { canvas: solo.canvas.id, target: ShareTarget::Channel { channel: general }, access: Some(ShareAccess::Edit) })
        .await
        .unwrap();

    // Standalone shared only with an unjoined public channel stays invisible to guests.
    let pub_shared = ada.call(Create { channel: None, title: "Public Shared".into(), blocks: vec![] }).await.unwrap();
    ada.call(Share {
        canvas: pub_shared.canvas.id,
        target: ShareTarget::Channel { channel: public_open },
        access: Some(ShareAccess::View),
    })
    .await
    .unwrap();
    assert_eq!(carol.call(Get { canvas: pub_shared.canvas.id }).await.unwrap().access, CanvasAccess::View);
    assert_eq!(guest.refused(Get { canvas: pub_shared.canvas.id }).await, ErrorCode::NotFound);

    // 3. Duplicate creates a new private standalone copy owned by caller.
    let copy = bob.call(Duplicate { canvas: solo.canvas.id, title: Some("Bob Copy".into()) }).await.unwrap();
    assert_eq!(copy.canvas.owner, bob.member());
    assert_eq!(copy.canvas.channel, None);
    assert_eq!(ada.refused(Get { canvas: copy.canvas.id }).await, ErrorCode::NotFound);

    // 4. Keyset-paginated `canvases.list` returns only what caller may see without duplicates.
    let page1 = ada.call(List { limit: Some(2), ..List::default() }).await.unwrap();
    assert_eq!(page1.canvases.len(), 2);
    assert!(page1.next.is_some());
    let page2 = ada.call(List { after: page1.next.clone(), limit: Some(10), ..List::default() }).await.unwrap();
    let listed_ids: Vec<CanvasId> = page1.canvases.iter().chain(&page2.canvases).map(|c| c.id).collect();
    assert!(listed_ids.contains(&solo.canvas.id));
    assert!(listed_ids.contains(&pub_canvas.canvas.id));
    assert!(!listed_ids.contains(&copy.canvas.id));

    // 5. Full-text search over title and block text obeys visibility strictly.
    let ada_hits =
        ada.call(SearchCanvases { query: "CRDT".into(), zone: None, sort: Sort::Relevance, after: None, limit: None }).await.unwrap();
    assert_eq!(ada_hits.hits.len(), 1);
    assert_eq!(ada_hits.hits[0].canvas.id, solo.canvas.id);
    let bob_secret_hits =
        bob.call(SearchCanvases { query: "roadmap".into(), zone: None, sort: Sort::Relevance, after: None, limit: None }).await.unwrap();
    assert!(bob_secret_hits.hits.is_empty(), "Bob must not find private channel canvas in search");
    let guest_pub_hits =
        guest.call(SearchCanvases { query: "Runbook".into(), zone: None, sort: Sort::Relevance, after: None, limit: None }).await.unwrap();
    assert!(guest_pub_hits.hits.is_empty(), "guest must not find unjoined public canvas in search");

    // 6. Archiving a channel makes its canvas view-only; deleting a canvas hides it from everyone.
    ada.call(Archive { channel: public_open }).await.unwrap();
    assert_eq!(bob.call(Get { canvas: pub_canvas.canvas.id }).await.unwrap().access, CanvasAccess::View);
    assert_eq!(bob.refused(Rename { canvas: pub_canvas.canvas.id, title: "After Archive".into() }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Delete { canvas: solo.canvas.id }).await, ErrorCode::Forbidden);
    ada.call(Delete { canvas: solo.canvas.id }).await.unwrap();
    assert_eq!(ada.refused(Get { canvas: solo.canvas.id }).await, ErrorCode::NotFound);

    // 7. New canvas methods and live WebSocket stay closed to bots.
    let app_created = ada
        .call(CreateApp {
            name: "Bot".into(),
            description: String::new(),
            scopes: vec![BotScope::ChannelsRead, BotScope::MessagesRead, BotScope::MessagesWrite],
        })
        .await
        .unwrap();
    let bot_tok = ada.call(CreateToken { app: app_created.id, name: "t".into() }).await.unwrap().token;
    let bot = Person { token: Some(bot_tok), ..ada.clone() };
    assert_eq!(bot.refused(List::default()).await, ErrorCode::Forbidden);
    assert_eq!(
        bot.refused(SearchCanvases { query: "Runbook".into(), zone: None, sort: Sort::Newest, after: None, limit: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(LiveCanvas::open(&bot, pub_canvas.canvas.id).await.unwrap_err(), 403);
}

/// Verifies concurrent editing (text + concurrent moves), late offline sends, idempotent retries,
/// ephemeral cursors, viewer presence, catch-up after compaction, and zero workspace event flooding.
#[sqlx::test]
async fn live_editing_convergence_offline_retries_cursors_and_compaction(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let created = ada
        .call(Create {
            channel: None,
            title: "Spec".into(),
            blocks: vec![
                NewBlock { kind: BlockKind::Paragraph, text: "Hello !".into(), ..NewBlock::default() },
                NewBlock { kind: BlockKind::Paragraph, text: "Second".into(), ..NewBlock::default() },
                NewBlock { kind: BlockKind::Paragraph, text: "Third".into(), ..NewBlock::default() },
            ],
        })
        .await
        .unwrap();
    let canvas_id = created.canvas.id;
    let b0 = created.blocks[0].id;
    let b1 = created.blocks[1].id;
    let b2 = created.blocks[2].id;
    ada.call(Share { canvas: canvas_id, target: ShareTarget::Member { member: bob.member() }, access: Some(ShareAccess::Edit) })
        .await
        .unwrap();

    let workspace_seq_before = ada.boot().await.seq;

    // Open live sockets for both Ada and Bob.
    let (mut ada_ws, seq_a, access_a, _) = LiveCanvas::connect(&ada, canvas_id, CanvasSeq::ZERO).await;
    assert_eq!(seq_a, CanvasSeq::ZERO);
    assert_eq!(access_a, CanvasAccess::Manage);
    let (mut bob_ws, _, access_b, viewers_b) = LiveCanvas::connect(&bob, canvas_id, CanvasSeq::ZERO).await;
    assert_eq!(access_b, CanvasAccess::Edit);
    assert!(viewers_b.contains(&ada.member()), "Bob sees Ada already viewing");
    assert_eq!(ada_ws.next().await, CanvasServerFrame::Viewer { member: bob.member(), present: true });

    // Cursors travel live and never echo back to the sender.
    let cur = CanvasCursor { block: b0, anchor: None, head: None };
    ada_ws.send(&CanvasClientFrame::Cursor { cursor: Some(cur) }).await;
    assert_eq!(bob_ws.next().await, CanvasServerFrame::Cursor { member: ada.member(), cursor: Some(cur) });
    ada_ws.send(&CanvasClientFrame::Ping).await;
    assert_eq!(ada_ws.next().await, CanvasServerFrame::Pong);

    // Find the CharId of the space at index 5 in "Hello !" so both type at the exact same spot.
    let initial_state = CanvasState::from_snapshot(&created.snapshot);
    let space_id = initial_state.block(b0).unwrap().text.visible_chars()[5].0;
    let base_clock = initial_state.max_clock();
    let r_a = Uuid::from_u128(0xAA01);
    let r_b = Uuid::from_u128(0xBB02);

    // Concurrent edits in the same block + concurrent moves of two blocks at once.
    let pos_after_all =
        PositionKey::between(Some(&initial_state.block(b2).unwrap().position), None, Stamp::new(base_clock + 20, r_a)).unwrap();
    let pos_before_all =
        PositionKey::between(None, Some(&initial_state.block(b0).unwrap().position), Stamp::new(base_clock + 20, r_b)).unwrap();

    let op_a_id = Uuid::now_v7();
    let op_b_id = Uuid::now_v7();
    let ops_a = vec![
        CanvasOp::InsertText { block: b0, start: CharId::new(base_clock + 1, r_a), origin: Some(space_id), text: "Ada".into() },
        CanvasOp::MoveBlock { block: b0, position: pos_after_all, stamp: Stamp::new(base_clock + 20, r_a) },
    ];
    let ops_b = vec![
        CanvasOp::InsertText { block: b0, start: CharId::new(base_clock + 1, r_b), origin: Some(space_id), text: "Bob".into() },
        CanvasOp::MoveBlock { block: b2, position: pos_before_all, stamp: Stamp::new(base_clock + 20, r_b) },
    ];

    let (res_a, res_b) = tokio::join!(
        ada.call(Apply { canvas: canvas_id, op_id: op_a_id, ops: ops_a.clone() }),
        bob.call(Apply { canvas: canvas_id, op_id: op_b_id, ops: ops_b }),
    );
    let out_a = res_a.unwrap();
    let out_b = res_b.unwrap();
    assert_ne!(out_a.seq, out_b.seq);

    // Repeated send of `op_a_id` changes nothing twice and returns the original sequence.
    let retry = ada.call(Apply { canvas: canvas_id, op_id: op_a_id, ops: ops_a }).await.unwrap();
    assert_eq!(retry.seq, out_a.seq);

    // Both concurrent texts survived, and both block moves survived (`[b2, b1, b0]`).
    let merged = ada.call(Get { canvas: canvas_id }).await.unwrap();
    let order: Vec<CanvasBlockId> = merged.blocks.iter().map(|b| b.id).collect();
    assert_eq!(order, vec![b2, b1, b0]);
    let b0_text = &merged.blocks.iter().find(|b| b.id == b0).unwrap().text;
    assert!(b0_text.contains("Ada") && b0_text.contains("Bob"), "Both concurrent edits must survive.");

    // Late offline edit based on the earlier `space_id` still merges cleanly.
    let late_clock = base_clock + 30;
    let late_op = vec![CanvasOp::InsertText {
        block: b0,
        start: CharId::new(late_clock, Uuid::from_u128(0xCC03)),
        origin: Some(space_id),
        text: "Offline ".into(),
    }];
    ada.call(Apply { canvas: canvas_id, op_id: Uuid::now_v7(), ops: late_op }).await.unwrap();
    let after_late = ada.call(Get { canvas: canvas_id }).await.unwrap();
    let b0_after_late = &after_late.blocks.iter().find(|b| b.id == b0).unwrap().text;
    assert!(b0_after_late.contains("Offline ") && b0_after_late.contains("Ada") && b0_after_late.contains("Bob"));

    // Catching up incrementally via `canvases.sync` returns every missed op in order.
    let synced = bob.call(CanvasSync { canvas: canvas_id, since: CanvasSeq::ZERO }).await.unwrap();
    match synced {
        SyncOutput::Ops { seq, ops } => {
            assert_eq!(seq, after_late.canvas.seq);
            assert_eq!(ops.len(), 3);
        }
        SyncOutput::Reload { .. } => panic!("Expected incremental ops before compaction"),
    }

    // Drive > 105 edits so compaction trims `canvas_ops`; a stale client at seq 0 must receive Reload.
    let mut saw_compaction = false;
    for clock in (late_clock + 50)..(late_clock + 155) {
        let out = ada
            .call(Apply {
                canvas: canvas_id,
                op_id: Uuid::now_v7(),
                ops: vec![CanvasOp::InsertText { block: b1, start: CharId::new(clock, r_a), origin: None, text: "x".into() }],
            })
            .await
            .unwrap();
        if out.compacted {
            saw_compaction = true;
        }
    }
    assert!(saw_compaction, "canvas_ops should compact after COMPACT_AFTER_OPS edits");
    let stale_sync = bob.call(CanvasSync { canvas: canvas_id, since: CanvasSeq::ZERO }).await.unwrap();
    assert!(matches!(stale_sync, SyncOutput::Reload { .. }), "stale client behind compaction must reload");

    // Keystrokes never advance the workspace event log.
    let workspace_seq_after = ada.boot().await.seq;
    assert_eq!(workspace_seq_after, workspace_seq_before, "canvas edits must not write to the workspace events table");

    ada_ws.close().await;
    bob_ws.close().await;
}

/// Verifies immediate live revocation and downgrade when shares, channel membership, canvas
/// deletion, or guest expiry change while a canvas is open.
#[sqlx::test]
async fn access_lost_while_canvas_is_open(db: PgPool) {
    let clock = Clock::default();
    let options = AppOptions { clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;

    // Case 1: Standalone share downgraded edit -> view, then revoked while Bob is connected.
    let solo = ada.call(Create { channel: None, title: "Live Share".into(), blocks: vec![] }).await.unwrap().canvas.id;
    ada.call(Share { canvas: solo, target: ShareTarget::Member { member: bob.member() }, access: Some(ShareAccess::Edit) }).await.unwrap();
    let (mut bob_ws, _, access, _) = LiveCanvas::connect(&bob, solo, CanvasSeq::ZERO).await;
    assert_eq!(access, CanvasAccess::Edit);

    // Downgrade to view: Bob receives `Access { View }` and his next edit is refused.
    ada.call(Share { canvas: solo, target: ShareTarget::Member { member: bob.member() }, access: Some(ShareAccess::View) }).await.unwrap();
    assert_eq!(bob_ws.next().await, CanvasServerFrame::Access { access: CanvasAccess::View });
    let op_id = Uuid::now_v7();
    let pos = PositionKey::between(None, None, Stamp::new(1, Uuid::from_u128(1))).unwrap();
    bob_ws.send(&CanvasClientFrame::Apply { op_id, ops: vec![create_para_op(CanvasBlockId::new(), pos, 1, Uuid::from_u128(1))] }).await;
    match bob_ws.next().await {
        CanvasServerFrame::Error { op_id: got, error } => {
            assert_eq!(got, Some(op_id));
            assert_eq!(error.code, ErrorCode::Forbidden);
        }
        _ => panic!("Expected Forbidden error on view-only apply."),
    }

    // Revoke share completely: Bob receives `Closing` at once.
    ada.call(Share { canvas: solo, target: ShareTarget::Member { member: bob.member() }, access: None }).await.unwrap();
    assert!(matches!(bob_ws.next().await, CanvasServerFrame::Closing { .. }));

    // Case 2: Removed from private channel while its canvas is open -> immediate `Closing`.
    let secret = ada.call(CreateChannel { name: "priv-live".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(InviteChannel { channel: secret, members: vec![bob.member()] }).await.unwrap();
    let ch_canvas = ada.call(Create { channel: Some(secret), title: "Private Doc".into(), blocks: vec![] }).await.unwrap().canvas.id;
    let (mut bob_priv, _, _, _) = LiveCanvas::connect(&bob, ch_canvas, CanvasSeq::ZERO).await;
    ada.call(RemoveMember { channel: secret, member: bob.member() }).await.unwrap();
    assert!(matches!(bob_priv.next().await, CanvasServerFrame::Closing { .. }));

    // Case 3: Guest expires while canvas is open -> immediate `Closing`.
    let expires_at = clock.now().checked_add(jiff::SignedDuration::from_secs(300)).unwrap();
    ada.call(SetRole { member: guest.member(), role: Role::Guest, channels: vec![], guest_expires_at: Some(expires_at) }).await.unwrap();
    ada.call(Share { canvas: solo, target: ShareTarget::Member { member: guest.member() }, access: Some(ShareAccess::View) })
        .await
        .unwrap();
    let (mut guest_ws, _, _, _) = LiveCanvas::connect(&guest, solo, CanvasSeq::ZERO).await;
    clock.advance(Duration::from_secs(301));
    assert!(matches!(guest_ws.next().await, CanvasServerFrame::Closing { .. }));

    // Case 4: Canvas deleted while open -> immediate `Closing`.
    let (mut ada_ws, _, _, _) = LiveCanvas::connect(&ada, solo, CanvasSeq::ZERO).await;
    ada.call(Delete { canvas: solo }).await.unwrap();
    assert!(matches!(ada_ws.next().await, CanvasServerFrame::Closing { .. }));
}

/// Verifies history version creation (initial, auto on time advance, manual), reading old versions,
/// and non-destructive restore creating a new version while preserving prior state.
#[sqlx::test]
async fn history_versions_and_restore(db: PgPool) {
    let clock = Clock::default();
    let options = AppOptions { canvas_max_dead_chars: 0, clock: clock.clone(), ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;

    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let created = ada
        .call(Create {
            channel: None,
            title: "V1 Title".into(),
            blocks: vec![NewBlock { kind: BlockKind::Paragraph, text: "Original text".into(), ..NewBlock::default() }],
        })
        .await
        .unwrap();
    let canvas_id = created.canvas.id;
    let block_id = created.blocks[0].id;
    ada.call(Share { canvas: canvas_id, target: ShareTarget::Member { member: bob.member() }, access: Some(ShareAccess::Edit) })
        .await
        .unwrap();

    // Initial version was recorded on creation.
    let v_list_1 = ada.call(Versions { canvas: canvas_id, after: None, limit: None }).await.unwrap();
    assert_eq!(v_list_1.versions.len(), 1);
    let v1_id = v_list_1.versions[0].id;
    assert_eq!(v_list_1.versions[0].author, ada.member());

    // Advance clock past auto-version interval and have Bob edit -> records automatic version.
    clock.advance(Duration::from_secs(11 * 60));
    let state = CanvasState::from_snapshot(&created.snapshot);
    let last_char = state.block(block_id).unwrap().text.visible_chars().last().unwrap().0;
    bob.call(Apply {
        canvas: canvas_id,
        op_id: Uuid::now_v7(),
        ops: vec![CanvasOp::InsertText {
            block: block_id,
            start: CharId::new(state.max_clock() + 1, Uuid::from_u128(2)),
            origin: Some(last_char),
            text: " + Bob edit".into(),
        }],
    })
    .await
    .unwrap();

    // Manual checkpoint by Ada.
    let v_manual = ada.call(SaveVersion { canvas: canvas_id, label: "Milestone".into() }).await.unwrap();
    assert_eq!(v_manual.label, "Milestone");

    // Make one more edit after the checkpoint, then restore back to V1.
    let latest = ada.call(Get { canvas: canvas_id }).await.unwrap();
    let latest_state = CanvasState::from_snapshot(&latest.snapshot);
    ada.call(Apply {
        canvas: canvas_id,
        op_id: Uuid::now_v7(),
        ops: vec![CanvasOp::InsertText {
            block: block_id,
            start: CharId::new(latest_state.max_clock() + 1, Uuid::from_u128(1)),
            origin: None,
            text: "Unsaved ".into(),
        }],
    })
    .await
    .unwrap();

    ada.call(Rename { canvas: canvas_id, title: "Draft".into() }).await.unwrap();
    let mut gateway = bob.listen().await;
    let restored = ada.call(RestoreVersion { canvas: canvas_id, version: v1_id }).await.unwrap();
    assert!(matches!(gateway.event().await.1, Event::CanvasUpdated {canvas} if canvas == restored.view.canvas));
    assert!(matches!(bob.call(CanvasSync { canvas: canvas_id, since: latest.canvas.seq }).await.unwrap(), SyncOutput::Reload { .. }));
    assert_eq!(restored.view.canvas.title, "V1 Title");
    assert_eq!(restored.view.blocks.len(), 1);
    assert_eq!(restored.view.blocks[0].text, "Original text");

    // Nothing was lost: V1, auto version, manual checkpoint, pre-restore snapshot, and restored version all exist.
    let all_versions = ada.call(Versions { canvas: canvas_id, after: None, limit: None }).await.unwrap();
    assert!(all_versions.versions.len() >= 5, "expected at least 5 versions, got {}", all_versions.versions.len());
    let read_v1 = bob.call(GetVersion { canvas: canvas_id, version: v1_id }).await.unwrap();
    assert_eq!(read_v1.blocks[0].text, "Original text");
    // Pre-restore unsaved edit is still readable in history.
    let pre_restore = all_versions.versions.iter().find(|v| v.label == "Before restore").unwrap();
    let read_pre = ada.call(GetVersion { canvas: canvas_id, version: pre_restore.id }).await.unwrap();
    assert!(read_pre.blocks[0].text.starts_with("Unsaved "));
}

/// An authorized file embed grants access. Private messages and channels stay hidden.
#[sqlx::test]
async fn hidden_embeds_never_leak_to_unauthorized_readers(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "top-secret-ops".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;

    let pub_msg = ada.post(general, "Public hello").await;
    let sec_msg = ada.post(secret, "Classified launch code 9999").await;
    let sec_file = ada.upload("secret-budget.txt", b"confidential".to_vec()).await;
    let source = ada
        .call(Post {
            channel: secret,
            text: "see file".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![sec_file.id],
            kind: rivet_core::message::PostKind::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    let created = ada
        .call(Create {
            channel: Some(general),
            title: "Mixed Embeds".into(),
            blocks: vec![
                NewBlock { kind: BlockKind::Embed, embed: Some(EmbedTarget::Message { message: sec_msg.id }), ..NewBlock::default() },
                NewBlock { kind: BlockKind::Embed, embed: Some(EmbedTarget::Channel { channel: secret }), ..NewBlock::default() },
                NewBlock { kind: BlockKind::Embed, embed: Some(EmbedTarget::File { file: sec_file.id }), ..NewBlock::default() },
                NewBlock { kind: BlockKind::Embed, embed: Some(EmbedTarget::Message { message: pub_msg.id }), ..NewBlock::default() },
                NewBlock {
                    kind: BlockKind::Embed,
                    embed: Some(EmbedTarget::Link { url: "https://example.com/guide".into(), title: Some("Guide".into()) }),
                    ..NewBlock::default()
                },
            ],
        })
        .await
        .unwrap();
    let canvas_id = created.canvas.id;

    // Ada (in `#top-secret-ops`) sees every embed resolved.
    assert!(matches!(&created.blocks[0].embed, Some(ResolvedEmbed::Message { message, .. }) if message.text.contains("9999")));
    assert!(matches!(&created.blocks[1].embed, Some(ResolvedEmbed::Channel { channel }) if channel.name == "top-secret-ops"));
    assert!(matches!(&created.blocks[2].embed, Some(ResolvedEmbed::File { file }) if file.name == "secret-budget.txt"));

    // Only the file can travel outside the private channel.
    let bob_view = bob.call(Get { canvas: canvas_id }).await.unwrap();
    let serialized = serde_json::to_string(&bob_view).unwrap();
    assert!(!serialized.contains(&sec_msg.text), "secret message text leaked");
    assert!(!serialized.contains("top-secret-ops"), "secret channel name leaked");

    assert_eq!(bob_view.blocks[0].embed, Some(ResolvedEmbed::Hidden { kind: HiddenEmbedKind::Message }));
    assert_eq!(bob_view.blocks[1].embed, Some(ResolvedEmbed::Hidden { kind: HiddenEmbedKind::Channel }));
    assert!(matches!(&bob_view.blocks[2].embed, Some(ResolvedEmbed::File {file}) if file.id == sec_file.id));
    assert!(matches!(&bob_view.blocks[3].embed, Some(ResolvedEmbed::Message { message, .. }) if message.text == "Public hello"));
    assert!(matches!(&bob_view.blocks[4].embed, Some(ResolvedEmbed::Link { url, .. }) if url == "https://example.com/guide"));

    // Same protection on `canvases.getVersion` and `canvases.resolveEmbeds`.
    let versions = bob.call(Versions { canvas: canvas_id, after: None, limit: None }).await.unwrap();
    let bob_ver = bob.call(GetVersion { canvas: canvas_id, version: versions.versions[0].id }).await.unwrap();
    assert_eq!(bob_ver.blocks[0].embed, Some(ResolvedEmbed::Hidden { kind: HiddenEmbedKind::Message }));

    let resolved = bob
        .call(ResolveEmbeds {
            canvas: canvas_id,
            targets: vec![EmbedTarget::Message { message: sec_msg.id }, EmbedTarget::Channel { channel: general }],
        })
        .await
        .unwrap();
    assert_eq!(resolved.embeds[0], ResolvedEmbed::Hidden { kind: HiddenEmbedKind::Message });
    assert!(matches!(&resolved.embeds[1], ResolvedEmbed::Channel { channel } if channel.id == general));

    ada.call(rivet_core::message::Delete { message: source.id }).await.unwrap();
    assert_eq!(bob.get_file(sec_file.id, false, &[]).await.status(), 200);
    // Removing the channel that still holds a file must also preserve the canvas grant.
    let held_file = ada.upload("held-budget.txt", b"held".to_vec()).await;
    ada.call(Post {
        channel: secret,
        text: String::new(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![held_file.id],
        kind: rivet_core::message::PostKind::default(),
        blocks: Vec::new(),
    })
    .await
    .unwrap();
    let embed = NewBlock { kind: BlockKind::Embed, embed: Some(EmbedTarget::File { file: held_file.id }), ..NewBlock::default() };
    ada.call(Create { channel: None, title: "Held file".into(), blocks: vec![embed] }).await.unwrap();
    ada.call(rivet_core::channel::Delete { channel: secret }).await.unwrap();
    assert_eq!(bob.get_file(sec_file.id, false, &[]).await.status(), 200);
    assert_eq!(ada.get_file(held_file.id, false, &[]).await.status(), 200);

    // Duplicating by Bob strips unreadable embeds so private target IDs do not copy over.
    let bob_copy = bob.call(Duplicate { canvas: canvas_id, title: None }).await.unwrap();
    assert_eq!(bob_copy.blocks.len(), 3, "only readable embeds should be copied");
}

/// Verifies block comments, single-level replies, resolve/reopen, filtering, and access control.
#[sqlx::test]
async fn comments_replies_resolve_and_permissions(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;

    let created = ada
        .call(Create {
            channel: None,
            title: "Design Doc".into(),
            blocks: vec![
                NewBlock { kind: BlockKind::Paragraph, text: "Block A".into(), ..NewBlock::default() },
                NewBlock { kind: BlockKind::Paragraph, text: "Block B".into(), ..NewBlock::default() },
            ],
        })
        .await
        .unwrap();
    let canvas_id = created.canvas.id;
    let block_a = created.blocks[0].id;
    let block_b = created.blocks[1].id;

    ada.call(Share { canvas: canvas_id, target: ShareTarget::Member { member: bob.member() }, access: Some(ShareAccess::View) })
        .await
        .unwrap();

    // Carol (no access) gets NotFound.
    assert_eq!(carol.refused(Comments { canvas: canvas_id, block: None, include_resolved: true }).await, ErrorCode::NotFound);

    // Ada adds a comment on block A and a reply; replying to a reply is refused.
    let root = ada.call(CommentAdd { canvas: canvas_id, block: block_a, parent: None, text: "Check latency".into() }).await.unwrap();
    let reply = ada.call(CommentAdd { canvas: canvas_id, block: block_a, parent: Some(root.id), text: "Under 5 ms".into() }).await.unwrap();
    assert_eq!(
        ada.refused(CommentAdd { canvas: canvas_id, block: block_a, parent: Some(reply.id), text: "Nested".into() }).await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(CommentAdd { canvas: canvas_id, block: block_b, parent: Some(root.id), text: "Wrong block".into() }).await,
        ErrorCode::Invalid
    );

    // View-only Bob can read comments, but cannot add or resolve them.
    let listed = bob.call(Comments { canvas: canvas_id, block: Some(block_a), include_resolved: true }).await.unwrap();
    assert_eq!(listed.threads.len(), 1);
    assert_eq!(listed.threads[0].replies.len(), 1);
    assert_eq!(
        bob.refused(CommentAdd { canvas: canvas_id, block: block_a, parent: None, text: "Nope".into() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(bob.refused(CommentResolve { canvas: canvas_id, comment: root.id, resolved: true }).await, ErrorCode::Forbidden);

    // Resolve hides thread when `include_resolved == false`; reopen brings it back.
    let resolved = ada.call(CommentResolve { canvas: canvas_id, comment: root.id, resolved: true }).await.unwrap();
    assert!(resolved.resolved_at.is_some());
    assert!(ada.call(Comments { canvas: canvas_id, block: None, include_resolved: false }).await.unwrap().threads.is_empty());
    let reopened = ada.call(CommentResolve { canvas: canvas_id, comment: root.id, resolved: false }).await.unwrap();
    assert!(reopened.resolved_at.is_none());
    assert_eq!(ada.call(Comments { canvas: canvas_id, block: None, include_resolved: false }).await.unwrap().threads.len(), 1);
}

/// Verifies title, text, batch, link embed, comment, and cursor rate limits.
#[sqlx::test]
async fn limits_are_enforced(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    // Title too long or multiline.
    assert_eq!(ada.refused(Create { channel: None, title: "x".repeat(MAX_TITLE + 1), blocks: vec![] }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(Create { channel: None, title: "a\nb".into(), blocks: vec![] }).await, ErrorCode::Invalid);

    // Block text too long.
    assert_eq!(
        ada.refused(Create {
            channel: None,
            title: "Big".into(),
            blocks: vec![NewBlock { kind: BlockKind::Paragraph, text: "a".repeat(MAX_BLOCK_TEXT + 1), ..NewBlock::default() }],
        })
        .await,
        ErrorCode::Invalid
    );

    // Disallowed embed URL scheme.
    assert_eq!(
        ada.refused(Create {
            channel: None,
            title: "Bad link".into(),
            blocks: vec![NewBlock {
                kind: BlockKind::Embed,
                embed: Some(EmbedTarget::Link { url: "javascript:alert(1)".into(), title: None }),
                ..NewBlock::default()
            }],
        })
        .await,
        ErrorCode::Invalid
    );

    let created = ada
        .call(Create {
            channel: None,
            title: "Limits".into(),
            blocks: vec![NewBlock { kind: BlockKind::Paragraph, text: "ok".into(), ..NewBlock::default() }],
        })
        .await
        .unwrap();
    let canvas_id = created.canvas.id;
    let block_id = created.blocks[0].id;

    let replica = Uuid::new_v4();
    let start = CharId::new(1, replica);
    let range = CanvasOp::DeleteText { block: block_id, targets: vec![CharRange { start, len: MAX_BLOCK_TEXT as u32 }] };
    assert_eq!(ada.refused(Apply { canvas: canvas_id, op_id: Uuid::now_v7(), ops: vec![range.clone(), range] }).await, ErrorCode::Invalid);
    for op in [
        CanvasOp::DeleteText { block: block_id, targets: vec![CharRange { start, len: u32::MAX }] },
        CanvasOp::DeleteBlock { block: block_id, stamp: Stamp::new(u64::MAX, replica) },
        CanvasOp::InsertText { block: block_id, start: CharId::new(u64::MAX - 2, replica), origin: None, text: "x".into() },
    ] {
        assert_eq!(ada.refused(Apply { canvas: canvas_id, op_id: Uuid::now_v7(), ops: vec![op] }).await, ErrorCode::Invalid);
    }
    for op in [
        CanvasOp::DeleteText { block: block_id, targets: vec![CharRange { start, len: 1 }] },
        CanvasOp::InsertText { block: block_id, start: CharId::new(3, replica), origin: Some(start), text: "x".into() },
        CanvasOp::InsertText { block: CanvasBlockId::new(), start, origin: None, text: "x".into() },
    ] {
        assert_eq!(ada.refused(Apply { canvas: canvas_id, op_id: Uuid::now_v7(), ops: vec![op] }).await, ErrorCode::Conflict);
    }
    assert_eq!(ada.call(Get { canvas: canvas_id }).await.unwrap().canvas.seq, CanvasSeq::ZERO);

    // Too many ops in one batch.
    let pos = PositionKey::between(None, None, Stamp::new(10, Uuid::from_u128(1))).unwrap();
    let too_many: Vec<CanvasOp> = (0..=MAX_OPS_PER_BATCH)
        .map(|i| CanvasOp::MoveBlock { block: block_id, position: pos.clone(), stamp: Stamp::new(10 + i as u64, Uuid::from_u128(1)) })
        .collect();
    assert_eq!(ada.refused(Apply { canvas: canvas_id, op_id: Uuid::now_v7(), ops: too_many }).await, ErrorCode::Invalid);

    // Overlong comment.
    assert_eq!(
        ada.refused(CommentAdd { canvas: canvas_id, block: block_id, parent: None, text: "c".repeat(MAX_COMMENT_TEXT + 1) }).await,
        ErrorCode::Invalid
    );

    // Rapid cursor frames are rate-limited (sending 5 back-to-back only forwards the first).
    ada.call(Share { canvas: canvas_id, target: ShareTarget::Member { member: bob.member() }, access: Some(ShareAccess::View) })
        .await
        .unwrap();
    let (mut ada_ws, _, _, _) = LiveCanvas::connect(&ada, canvas_id, CanvasSeq::ZERO).await;
    let (mut bob_ws, _, _, _) = LiveCanvas::connect(&bob, canvas_id, CanvasSeq::ZERO).await;
    let _ = ada_ws.next().await; // Bob joined

    let cur = CanvasCursor { block: block_id, anchor: None, head: None };
    for _ in 0..5 {
        ada_ws.send(&CanvasClientFrame::Cursor { cursor: Some(cur) }).await;
    }
    assert_eq!(bob_ws.next().await, CanvasServerFrame::Cursor { member: ada.member(), cursor: Some(cur) });
    // Send a Ping from Ada and wait for Pong, then a Ping from Bob: no second cursor slipped through.
    ada_ws.send(&CanvasClientFrame::Ping).await;
    assert_eq!(ada_ws.next().await, CanvasServerFrame::Pong);
    bob_ws.send(&CanvasClientFrame::Ping).await;
    assert_eq!(bob_ws.next().await, CanvasServerFrame::Pong);

    ada_ws.close().await;
    bob_ws.close().await;
}

/// Verifies live ops, ephemeral viewer discovery, cursors, and instant access revocation across
/// two separate server instances sharing one Postgres database (using `harness::server_pool`) and
/// a shared bus.
#[sqlx::test]
async fn two_servers_sync_ops_viewers_cursors_and_revocation(db: PgPool) {
    let shared_bus = match env::var("REDIS_URL") {
        Ok(url) => Bus::redis(&url).await.unwrap(),
        Err(_) => Bus::local(),
    };
    let server1 = serve_with(db.clone(), shared_bus.clone(), AppOptions { canvas_max_dead_chars: 0, ..AppOptions::default() }).await;
    let server2 = serve_with(db, shared_bus, AppOptions::default()).await;

    let ada = Person::founder(&server1, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await.at(&server2);

    let created = ada
        .call(Create {
            channel: None,
            title: "Multi-server Doc".into(),
            blocks: vec![NewBlock { kind: BlockKind::Paragraph, text: "Start".into(), ..NewBlock::default() }],
        })
        .await
        .unwrap();
    let canvas_id = created.canvas.id;
    let block_id = created.blocks[0].id;
    ada.call(Share { canvas: canvas_id, target: ShareTarget::Member { member: bob.member() }, access: Some(ShareAccess::Edit) })
        .await
        .unwrap();

    // Ada opens on Server 1; Bob opens on Server 2 and discovers Ada via cross-server Join/Present.
    let (mut ada_ws, _, _, _) = LiveCanvas::connect(&ada, canvas_id, CanvasSeq::ZERO).await;
    let (mut bob_ws, _, _, viewers) = LiveCanvas::connect(&bob, canvas_id, CanvasSeq::ZERO).await;
    assert_eq!(ada_ws.next().await, CanvasServerFrame::Viewer { member: bob.member(), present: true });
    if !viewers.contains(&ada.member()) {
        assert_eq!(bob_ws.next().await, CanvasServerFrame::Viewer { member: ada.member(), present: true });
    }

    // Cursor from Ada on Server 1 reaches Bob on Server 2.
    let cur = CanvasCursor { block: block_id, anchor: None, head: None };
    ada_ws.send(&CanvasClientFrame::Cursor { cursor: Some(cur) }).await;
    assert_eq!(bob_ws.next().await, CanvasServerFrame::Cursor { member: ada.member(), cursor: Some(cur) });

    // Edit sent on Server 1 reaches Bob's live socket on Server 2.
    let state = CanvasState::from_snapshot(&created.snapshot);
    let op_id = Uuid::now_v7();
    ada_ws
        .send(&CanvasClientFrame::Apply {
            op_id,
            ops: vec![CanvasOp::InsertText {
                block: block_id,
                start: CharId::new(state.max_clock() + 1, Uuid::from_u128(1)),
                origin: None,
                text: "Live ".into(),
            }],
        })
        .await;
    // Bob on Server 2 receives the committed Ops frame.
    let received_ops = loop {
        match bob_ws.next().await {
            CanvasServerFrame::Ops { entry } => break entry,
            CanvasServerFrame::Viewer { .. } => {}
            _ => panic!("Expected Ops on Server 2."),
        }
    };
    assert_eq!(received_ops.op_id, op_id);
    assert_eq!(bob.call(Get { canvas: canvas_id }).await.unwrap().blocks[0].text, "Live Start");

    let start = CharId::new(state.max_clock() + 1, Uuid::from_u128(1));
    let delete = CanvasOp::DeleteText { block: block_id, targets: vec![CharRange { start, len: 5 }] };
    let out = ada.call(Apply { canvas: canvas_id, op_id: Uuid::now_v7(), ops: vec![delete] }).await.unwrap();
    assert!(out.compacted);
    let cleaned = bob.call(Get { canvas: canvas_id }).await.unwrap();
    for socket in [&mut ada_ws, &mut bob_ws] {
        loop {
            match socket.next().await {
                CanvasServerFrame::Reload { seq, snapshot } => {
                    assert_eq!(seq, out.seq);
                    assert!(snapshot == cleaned.snapshot);
                    break;
                }
                CanvasServerFrame::Ack { .. } | CanvasServerFrame::Viewer { .. } | CanvasServerFrame::Ops { .. } => {}
                _ => panic!("Expected a cleanup snapshot."),
            }
        }
    }
    ada_ws.send(&CanvasClientFrame::Apply { op_id, ops: received_ops.ops.clone() }).await;
    assert!(matches!(ada_ws.next().await, CanvasServerFrame::Ack { op_id: id, seq } if id == op_id && seq == received_ops.seq));
    assert!(matches!(ada_ws.next().await, CanvasServerFrame::Reload { snapshot, .. } if snapshot == cleaned.snapshot));
    let retry = ada.call(Apply { canvas: canvas_id, op_id, ops: received_ops.ops }).await.unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.seq, received_ops.seq);
    assert!(ada.call(Get { canvas: canvas_id }).await.unwrap().snapshot == cleaned.snapshot);
    let insert = |origin| CanvasOp::InsertText {
        block: block_id,
        start: CharId::new(state.max_clock() + 10, Uuid::from_u128(2)),
        origin: Some(origin),
        text: "x".into(),
    };
    bob_ws.send(&CanvasClientFrame::Apply { op_id: Uuid::now_v7(), ops: vec![insert(start)] }).await;
    assert!(matches!(bob_ws.next().await, CanvasServerFrame::Reload { seq, .. } if seq == out.seq));
    let anchor = state.block(block_id).unwrap().text.visible_chars()[0].0;
    bob.call(Apply { canvas: canvas_id, op_id: Uuid::now_v7(), ops: vec![insert(anchor)] }).await.unwrap();
    for socket in [&mut ada_ws, &mut bob_ws] {
        let CanvasServerFrame::Ops { entry } = socket.next().await else { panic!("Expected a live edit.") };
        let mut replica = CanvasState::from_snapshot(&cleaned.snapshot);
        replica.apply_ops(&entry.ops);
        assert!(replica.to_snapshot() == ada.call(Get { canvas: canvas_id }).await.unwrap().snapshot);
    }

    // Revoking Bob's share on Server 1 closes Bob's live socket on Server 2 immediately.
    ada.call(Share { canvas: canvas_id, target: ShareTarget::Member { member: bob.member() }, access: None }).await.unwrap();
    loop {
        match bob_ws.next().await {
            CanvasServerFrame::Closing { .. } => break,
            CanvasServerFrame::Viewer { .. } => {}
            _ => panic!("Expected Closing on Server 2 after revocation."),
        }
    }
    ada_ws.close().await;
}

/// A live file embed protects an upload. A guessed file ID never grants access.
#[sqlx::test]
async fn canvas_uploads_follow_embeds_and_reader_access(db: PgPool) {
    let (address, _dir, storage) = serve_temp(db.clone(), 1_000_000).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let mut image = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(16, 16).write_to(&mut image, image::ImageFormat::Png).unwrap();
    let file = ada.upload("photo.png", image.into_inner()).await;
    let target = EmbedTarget::File { file: file.id };
    let create = Create {
        channel: None,
        title: String::new(),
        blocks: vec![NewBlock { kind: BlockKind::Embed, embed: Some(target.clone()), ..NewBlock::default() }],
    };
    let forged = bob.call(create.clone()).await.unwrap();
    let readers = ShareTarget::Channel { channel: ada.channel("general").await };
    bob.call(Share { canvas: forged.canvas.id, target: readers, access: Some(ShareAccess::Edit) }).await.unwrap();
    // The uploader edits the same block without choosing the file.
    ada.call(Apply {
        canvas: forged.canvas.id,
        op_id: Uuid::now_v7(),
        ops: vec![CanvasOp::SetBlockChecked { block: forged.blocks[0].id, checked: true, stamp: Stamp::new(5, Uuid::new_v4()) }],
    })
    .await
    .unwrap();
    for person in [&bob, &carol] {
        assert_eq!(person.get_file(file.id, false, &[]).await.status(), 404);
        assert_eq!(person.get_file(file.id, true, &[]).await.status(), 404);
    }
    assert!(bob.call(Duplicate { canvas: forged.canvas.id, title: None }).await.unwrap().blocks.is_empty());
    let view = ada.call(create).await.unwrap();
    let canvas = view.canvas.id;
    let share = ShareTarget::Member { member: bob.member() };
    ada.call(Share { canvas, target: share, access: Some(ShareAccess::Edit) }).await.unwrap();
    let version = ada.call(SaveVersion { canvas, label: "Save".into() }).await.unwrap().id;
    let sweep = || rivet_server::files::sweep_once(&db, &storage, Duration::ZERO);
    assert_eq!(sweep().await.unwrap().expired_files, 0);
    assert!(matches!(&bob.call(Get { canvas }).await.unwrap().blocks[0].embed, Some(ResolvedEmbed::File { file: f }) if f.id == file.id));
    for thumb in [false, true] {
        assert_eq!(bob.get_file(file.id, thumb, &[]).await.status(), 200);
        assert_eq!(carol.get_file(file.id, thumb, &[]).await.status(), 404);
    }
    let set = |embed, clock| Apply {
        canvas,
        op_id: Uuid::now_v7(),
        ops: vec![CanvasOp::SetBlockEmbed { block: view.blocks[0].id, embed, stamp: Stamp::new(clock, Uuid::new_v4()) }],
    };
    bob.call(set(None, 10)).await.unwrap();
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 404);
    bob.call(RestoreVersion { canvas, version }).await.unwrap();
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 404);
    ada.call(set(None, 20)).await.unwrap();
    ada.call(RestoreVersion { canvas, version }).await.unwrap();
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 200);
    ada.call(Share { canvas, target: share, access: None }).await.unwrap();
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 404);
    ada.call(Share { canvas, target: share, access: Some(ShareAccess::View) }).await.unwrap();
    ada.call(set(None, 30)).await.unwrap();
    ada.call(set(Some(target), 31)).await.unwrap();
    let copy = bob.call(Duplicate { canvas, title: None }).await.unwrap();
    ada.call(Delete { canvas }).await.unwrap();
    assert_eq!(sweep().await.unwrap().expired_files, 0);
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 200);
    bob.call(Delete { canvas: copy.canvas.id }).await.unwrap();
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 404);
    assert_eq!(sweep().await.unwrap().expired_files, 1);
}

/// A receipt still covers a block after cleanup discards its tombstone and log entry.
#[sqlx::test]
async fn retired_block_cannot_return_on_retry(db: PgPool) {
    let address = serve_with(db, Bus::local(), AppOptions { canvas_max_dead_blocks: 0, ..AppOptions::default() }).await;
    let ada = Person::founder(&address, "Ada").await;
    let canvas = ada.call(Create { channel: None, title: String::new(), blocks: vec![] }).await.unwrap().canvas.id;
    let replica = Uuid::new_v4();
    let block = CanvasBlockId::new();
    let pos = PositionKey::between(None, None, Stamp::new(1, replica)).unwrap();
    let create = Apply { canvas, op_id: Uuid::now_v7(), ops: vec![create_para_op(block, pos, 1, replica)] };
    let first = ada.call(create.clone()).await.unwrap();
    let delete = CanvasOp::DeleteBlock { block, stamp: Stamp::new(2, replica) };
    let insert = CanvasOp::InsertText { block, start: CharId::new(3, replica), origin: None, text: "x".into() };
    assert_eq!(ada.refused(Apply { canvas, op_id: Uuid::now_v7(), ops: vec![delete.clone(), insert] }).await, ErrorCode::Conflict);
    assert!(ada.call(Apply { canvas, op_id: Uuid::now_v7(), ops: vec![delete] }).await.unwrap().compacted);
    assert_eq!(ada.call(create).await.unwrap().seq, first.seq);
    assert!(ada.call(Get { canvas }).await.unwrap().snapshot.blocks.is_empty());
}

/// Someone who joins a channel after a share ended never sees the canvas in earlier events.
#[sqlx::test]
async fn replay_hides_canvases_whose_share_ended(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let plans = ada.call(CreateChannel { name: "plans".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let start = bob.boot().await.seq;

    let mut canvases = Vec::new();
    for title in ["Withdrawn", "Still shared"] {
        let canvas = ada.call(Create { channel: None, title: title.into(), blocks: Vec::new() }).await.unwrap().canvas.id;
        ada.call(Share { canvas, target: ShareTarget::Channel { channel: plans }, access: Some(ShareAccess::View) }).await.unwrap();
        canvases.push(canvas);
    }
    ada.call(Share { canvas: canvases[0], target: ShareTarget::Channel { channel: plans }, access: None }).await.unwrap();
    ada.call(InviteChannel { channel: plans, members: vec![bob.member()] }).await.unwrap();
    assert_eq!(bob.refused(Get { canvas: canvases[0] }).await, ErrorCode::NotFound);

    let mut replay = bob.connect(start).await;
    let mut seen = Vec::new();
    loop {
        match replay.next().await {
            ServerFrame::Event { event: Event::CanvasUpdated { canvas }, .. } => seen.push(canvas.id),
            ServerFrame::Ready { .. } => break,
            _ => {}
        }
    }
    assert!(seen.contains(&canvases[1]), "a canvas that is still shared must arrive");
    assert!(!seen.contains(&canvases[0]), "an old event showed a canvas whose share ended");
}

/// Deleting a channel waits for an edit of its canvas before it locks any file of the channel.
#[sqlx::test]
async fn channel_deletion_locks_the_canvas_before_its_files(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let plans = ada.call(CreateChannel { name: "plans".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let file = ada.upload("plan.txt", b"plan".to_vec()).await;
    ada.call(Post {
        channel: plans,
        text: String::new(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![file.id],
        kind: rivet_core::message::PostKind::default(),
        blocks: Vec::new(),
    })
    .await
    .unwrap();
    let canvas = ada.call(Create { channel: Some(plans), title: "Plan".into(), blocks: Vec::new() }).await.unwrap().canvas.id;

    // Stand in for a live edit that holds its canvas and has not reached the file yet.
    let mut edit = db.begin().await.unwrap();
    sqlx::query("select id from canvases where id = $1 for no key update").bind(canvas).execute(&mut *edit).await.unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *edit).await.unwrap();
    let finish = async {
        wait_for_xact_lock_waiter(&db, &xid).await;
        // `nowait` fails at once if the waiting deletion already holds the file.
        sqlx::query("select id from files where id = $1 for update nowait").bind(file.id).execute(&mut *edit).await.unwrap();
        edit.commit().await.unwrap();
    };
    let (deleted, ()) = tokio::join!(ada.call(rivet_core::channel::Delete { channel: plans }), finish);
    deleted.unwrap();
    assert_eq!(ada.refused(Get { canvas }).await, ErrorCode::NotFound);
}
