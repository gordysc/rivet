//! End-to-end tests running the real `rivet-server` in-process through `Api`, `gateway`, and `Store`.

#![expect(clippy::unwrap_used, reason = "a failed unwrap is a failed test")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jiff::Timestamp;
use rivet_client::{Api, GatewayHandle, Item, Store, Update, Url, gateway};
use rivet_core::account::{Secret, SignOut, SignUp};
use rivet_core::channel::MarkRead;
use rivet_core::event::ClientFrame;
use rivet_core::message::{Anchor, Delete, Edit, History, Post, React};
use rivet_core::workspace::{AcceptInvite, Boot, Create, CreateInvite, Role};
use rivet_core::{ChannelId, ErrorCode, EventSeq};
use rivet_server::App;
use rivet_server::app::AppOptions;
use rivet_server::bus::Bus;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use uuid::Uuid;

#[path = "sync/randomized.rs"]
mod randomized;

/// Shared password used by test accounts in this file.
const PASSWORD: &str = "correct horse battery";

/// Starts a real `rivet-server` on an ephemeral localhost port.
async fn serve(db: PgPool) -> SocketAddr {
    serve_with(db, AppOptions::default()).await
}

/// Starts a server with its own options, such as limits that a long test would otherwise reach.
async fn serve_with(test_db: PgPool, options: AppOptions) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Workers can outlive the test. A clone of the test pool would keep the permits
    // that sqlx needs to drop the database. The close event keeps no such clone.
    let closed = test_db.close_event();
    let server_db = PgPoolOptions::new()
        .max_connections(5)
        .idle_timeout(Duration::from_secs(1))
        .connect_lazy_with((*test_db.connect_options()).clone());
    let app = App::with_options(server_db.clone(), Bus::local(), options);
    tokio::spawn(async move {
        axum::serve(listener, app.router())
            .with_graceful_shutdown(async move {
                closed.await;
                server_db.close().await;
            })
            .await
            .unwrap();
    });
    addr
}

/// Builds an [`Api`] client pointing at the local test server `addr`.
fn api_for(addr: SocketAddr) -> Api {
    Api::new(Url::parse(&format!("http://{addr}")).unwrap()).unwrap()
}

/// A small TCP proxy whose connections can be severed and re-enabled on demand.
struct CuttableProxy {
    /// Local address that test clients connect to.
    addr: SocketAddr,
    /// Atomic flag controlling whether new connections are accepted (`Arc` shares it with tasks).
    open: Arc<AtomicBool>,
    /// Notification broadcast to abort active proxied connections when [`Self::cut`] runs.
    cut_signal: Arc<Notify>,
}

impl CuttableProxy {
    /// Starts forwarding TCP connections from an ephemeral local port to `upstream`.
    async fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let open = Arc::new(AtomicBool::new(true));
        let cut_signal = Arc::new(Notify::new());

        // Clone `Arc` handles before `move` so the spawned accept loop owns its own references.
        let accept_open = Arc::clone(&open);
        let accept_cut = Arc::clone(&cut_signal);
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else { break };
                if !accept_open.load(Ordering::SeqCst) {
                    drop(client);
                    continue;
                }
                let conn_cut = Arc::clone(&accept_cut);
                let conn_open = Arc::clone(&accept_open);
                tokio::spawn(async move {
                    let Ok(mut server) = TcpStream::connect(upstream).await else { return };
                    if !conn_open.load(Ordering::SeqCst) {
                        return;
                    }
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                        () = conn_cut.notified() => {}
                    }
                });
            }
        });

        Self { addr, open, cut_signal }
    }

    /// Rejects new connections and terminates all currently open proxied sockets.
    fn cut(&self) {
        self.open.store(false, Ordering::SeqCst);
        self.cut_signal.notify_waiters();
    }

    /// Allows new connections to reach `upstream` again.
    fn resume(&self) {
        self.open.store(true, Ordering::SeqCst);
    }
}

/// Drives a [`Store`] from gateway updates until `pred` returns `true`, returning that update.
///
/// `pred` takes `impl FnMut` so callers can mutate local flags across multiple updates.
async fn drive_until(
    updates: &mut mpsc::Receiver<Update>,
    store: &mut Store,
    now: Timestamp,
    mut pred: impl FnMut(&Store, &Update) -> bool,
) -> Update {
    timeout(Duration::from_secs(10), async {
        loop {
            let update = updates.recv().await.expect("gateway closed unexpectedly");
            match &update {
                Update::Online { active } => store.set_active(active.clone()),
                Update::Event { seq, event } => {
                    store.apply(*seq, event.clone());
                }
                Update::Signal(signal) => store.signal(signal.clone(), now),
                Update::Connecting | Update::Reload | Update::Offline { .. } | Update::SignedOut(_) => {}
            }
            if pred(store, &update) {
                return update;
            }
        }
    })
    .await
    .expect("timed out waiting for gateway update")
}

/// Registers two accounts that can share any number of workspaces.
async fn accounts(server: SocketAddr) -> [Api; 2] {
    let base = api_for(server);
    let ada_session =
        base.call(SignUp { email: "ada@example.com".into(), name: "Ada Lovelace".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    let ada_account = base.with_token(ada_session.token);
    let bob_session =
        base.call(SignUp { email: "bob@example.com".into(), name: "Bob Builder".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    let bob_account = base.with_token(bob_session.token);
    [ada_account, bob_account]
}

/// Creates an independent workspace with Ada as owner and Bob as a member.
async fn workspace([ada_account, bob_account]: &[Api; 2]) -> [Api; 2] {
    let ws = ada_account.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let ada_api = ada_account.with_workspace(ws.workspace.id);

    let invite = ada_api.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    let bob_ws = bob_account.call(AcceptInvite { code: invite.code }).await.unwrap();
    let bob_api = bob_account.with_workspace(bob_ws.workspace.id);

    [ada_api, bob_api]
}

/// Signs up Ada and Bob in one workspace, boots both stores, and connects both gateways.
async fn sign_up_and_boot(
    server: SocketAddr,
) -> (Api, Store, GatewayHandle, mpsc::Receiver<Update>, ChannelId, Api, Store, GatewayHandle, mpsc::Receiver<Update>) {
    let [ada_api, bob_api] = workspace(&accounts(server).await).await;
    let ada_boot = ada_api.call(Boot {}).await.unwrap();
    let general = ada_boot.channels.iter().find(|c| c.channel.name == "general").unwrap().channel.id;
    let mut ada_store = Store::new(ada_boot).unwrap();
    let (ada_gw, mut ada_rx) = gateway::connect(ada_api.clone(), ada_store.seq());

    let bob_boot = bob_api.call(Boot {}).await.unwrap();
    let mut bob_store = Store::new(bob_boot).unwrap();
    let (bob_gw, mut bob_rx) = gateway::connect(bob_api.clone(), bob_store.seq());

    let now = Timestamp::from_second(1_700_000_000).unwrap();
    drive_until(&mut ada_rx, &mut ada_store, now, |_, u| matches!(u, Update::Online { .. })).await;
    drive_until(&mut bob_rx, &mut bob_store, now, |_, u| matches!(u, Update::Online { .. })).await;

    // Load initial empty pages so both timelines track live messages.
    let hist_req = History { channel: general, thread: None, from: Anchor::Latest, limit: 50 };
    ada_store.add_page(hist_req.clone(), ada_api.call(hist_req.clone()).await.unwrap());
    bob_store.add_page(hist_req.clone(), bob_api.call(hist_req).await.unwrap());

    (ada_api, ada_store, ada_gw, ada_rx, general, bob_api, bob_store, bob_gw, bob_rx)
}

/// Returns the display texts of every item currently loaded in `channel`.
fn channel_texts(store: &Store, channel: ChannelId) -> Vec<String> {
    store
        .timeline(channel)
        .unwrap()
        .items()
        .iter()
        .map(|item| match item {
            Item::Message(m) => m.text.clone(),
            Item::Pending { text, .. } => format!("pending:{text}"),
        })
        .collect()
}

/// Exercises live chat, optimistic sends, threads, reactions, edits, deletes, typing, and unreads.
#[sqlx::test(migrations = "../rivet-server/migrations")]
async fn two_people_chat_with_threads_reactions_typing_and_unreads(db: PgPool) {
    let server = serve(db).await;
    let (ada_api, mut ada_store, ada_gw, mut ada_rx, general, bob_api, mut bob_store, bob_gw, mut bob_rx) = sign_up_and_boot(server).await;
    let now = Timestamp::from_second(1_700_000_000).unwrap();

    // Ada posts optimistically: HTTP answer and gateway event must produce exactly one copy.
    let post = Post {
        channel: general,
        text: "hello team".into(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: Vec::new(),
        kind: Default::default(),
        blocks: Vec::new(),
    };
    ada_store.post_started(&post, now);
    assert_eq!(channel_texts(&ada_store, general), ["pending:hello team"]);

    let sent = ada_api.call(post.clone()).await.unwrap();
    ada_store.post_finished(post.nonce, sent.clone());
    assert_eq!(channel_texts(&ada_store, general), ["hello team"]);

    // Wait for the matching gateway event on Ada's side and confirm no duplicate appears.
    drive_until(&mut ada_rx, &mut ada_store, now, |s, _| s.seq() >= sent.seq).await;
    assert_eq!(channel_texts(&ada_store, general), ["hello team"]);
    assert!(!ada_store.unread(general).has_unread);

    // Bob receives Ada's message live and sees the channel unread.
    drive_until(&mut bob_rx, &mut bob_store, now, |s, _| s.seq() >= sent.seq).await;
    assert_eq!(channel_texts(&bob_store, general), ["hello team"]);
    assert!(bob_store.unread(general).has_unread);

    // Bob marks read; MembershipUpdated clears his unread count.
    bob_api.call(MarkRead { channel: general, seq: sent.seq }).await.unwrap();
    drive_until(&mut bob_rx, &mut bob_store, now, |s, _| !s.unread(general).has_unread).await;

    // Bob types, Ada sees him typing, then Bob mentions Ada in a broadcast reply.
    bob_gw.send(ClientFrame::Typing { channel: general, thread: None });
    drive_until(&mut ada_rx, &mut ada_store, now, |s, _| s.typing(general, None, now) == vec![bob_store.me().id]).await;

    // Load the thread in Ada's store before replies arrive.
    let thread_req = History { channel: general, thread: Some(sent.id), from: Anchor::Latest, limit: 50 };
    ada_store.add_page(thread_req.clone(), ada_api.call(thread_req).await.unwrap());

    let plain_reply = bob_api
        .call(Post {
            channel: general,
            text: "plain reply".into(),
            thread: Some(sent.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let broadcast_reply = bob_api
        .call(Post {
            channel: general,
            text: format!("<@{}> broadcast reply", ada_store.me().id),
            thread: Some(sent.id),
            broadcast: true,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // Ada receives both replies plus the root's updated ThreadSummary.
    let mut got_notify = false;
    drive_until(&mut ada_rx, &mut ada_store, now, |s, u| {
        if let Update::Event { event: rivet_core::Event::MessagePosted { message, .. }, .. } = u
            && message.id == broadcast_reply.id
        {
            got_notify = true;
        }
        s.thread(sent.id).is_some_and(|t| t.items().len() == 3)
            && matches!(
                s.timeline(general).unwrap().items().first(),
                Some(Item::Message(m)) if m.replies.as_ref().is_some_and(|r| r.count == 2)
            )
    })
    .await;
    assert!(got_notify);
    assert_eq!(ada_store.unread(general).mentions, 1);
    assert_eq!(ada_store.total_mentions(), 1);
    assert_eq!(channel_texts(&ada_store, general), ["hello team", &broadcast_reply.text]);

    // React to the broadcast reply and confirm both channel and thread update.
    bob_api.call(React { message: broadcast_reply.id, emoji: "tada".into(), on: true }).await.unwrap();
    drive_until(&mut ada_rx, &mut ada_store, now, |s, _| {
        matches!(s.timeline(general).unwrap().items().get(1), Some(Item::Message(m)) if m.reactions.len() == 1)
            && matches!(s.thread(sent.id).unwrap().items().get(2), Some(Item::Message(m)) if m.reactions.len() == 1)
    })
    .await;

    // Edit the plain reply, then delete it (no replies -> removed) and delete the root (has 1 reply left -> tombstone).
    bob_api.call(Edit { message: plain_reply.id, text: "edited reply".into(), blocks: None }).await.unwrap();
    drive_until(
        &mut ada_rx,
        &mut ada_store,
        now,
        |s, _| matches!(s.thread(sent.id).unwrap().items().get(1), Some(Item::Message(m)) if m.text == "edited reply"),
    )
    .await;

    bob_api.call(Delete { message: plain_reply.id }).await.unwrap();
    ada_api.call(Delete { message: sent.id }).await.unwrap();
    drive_until(&mut ada_rx, &mut ada_store, now, |s, _| {
        s.thread(sent.id).unwrap().items().len() == 2
            && matches!(s.timeline(general).unwrap().items().first(), Some(Item::Message(m)) if m.deleted && m.replies.as_ref().is_some_and(|r| r.count == 1))
    })
    .await;

    drop(ada_gw);
    drop(bob_gw);
}

/// Exercises dropping a live TCP connection, posting while offline, and catching up on reconnect.
#[sqlx::test(migrations = "../rivet-server/migrations")]
async fn cutting_the_connection_loses_and_doubles_nothing(db: PgPool) {
    let server = serve(db).await;
    let proxy = CuttableProxy::start(server).await;
    let now = Timestamp::from_second(1_700_000_000).unwrap();

    // Ada talks directly to the server; Bob talks through the cuttable proxy.
    let ada_base = api_for(server);
    let ada_session =
        ada_base.call(SignUp { email: "ada@example.com".into(), name: "Ada".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    let ada_account = ada_base.with_token(ada_session.token);
    let ws = ada_account.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let ada_api = ada_account.with_workspace(ws.workspace.id);
    let invite = ada_api.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();

    let bob_base = api_for(proxy.addr);
    let bob_session =
        bob_base.call(SignUp { email: "bob@example.com".into(), name: "Bob".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    let bob_account = bob_base.with_token(bob_session.token);
    let bob_ws = bob_account.call(AcceptInvite { code: invite.code }).await.unwrap();
    let bob_api = bob_account.with_workspace(bob_ws.workspace.id);

    let bob_boot = bob_api.call(Boot {}).await.unwrap();
    let general = bob_boot.channels.iter().find(|c| c.channel.name == "general").unwrap().channel.id;
    let mut bob_store = Store::new(bob_boot).unwrap();
    let hist_req = History { channel: general, thread: None, from: Anchor::Latest, limit: 50 };
    bob_store.add_page(hist_req.clone(), bob_api.call(hist_req).await.unwrap());

    let (bob_gw, mut bob_rx) = gateway::connect(bob_api.clone(), bob_store.seq());
    drive_until(&mut bob_rx, &mut bob_store, now, |_, u| matches!(u, Update::Online { .. })).await;

    // Send two messages before cutting.
    for i in 0..2 {
        ada_api
            .call(Post {
                channel: general,
                text: format!("msg-{i}"),
                thread: None,
                broadcast: false,
                nonce: Uuid::new_v4(),
                files: Vec::new(),
                kind: Default::default(),
                blocks: Vec::new(),
            })
            .await
            .unwrap();
    }
    drive_until(&mut bob_rx, &mut bob_store, now, |s, _| s.timeline(general).unwrap().items().len() == 2).await;

    // Sever the TCP proxy and confirm Bob goes offline.
    proxy.cut();
    drive_until(&mut bob_rx, &mut bob_store, now, |_, u| matches!(u, Update::Offline { .. })).await;

    // Ada posts 10 messages while Bob is disconnected.
    for i in 2..12 {
        ada_api
            .call(Post {
                channel: general,
                text: format!("msg-{i}"),
                thread: None,
                broadcast: false,
                nonce: Uuid::new_v4(),
                files: Vec::new(),
                kind: Default::default(),
                blocks: Vec::new(),
            })
            .await
            .unwrap();
    }

    // Restore the proxy; Bob reconnects, resumes from his last seq, and catches up cleanly.
    proxy.resume();
    drive_until(&mut bob_rx, &mut bob_store, now, |_, u| matches!(u, Update::Online { .. })).await;

    // One more live message after reconnect.
    ada_api
        .call(Post {
            channel: general,
            text: "msg-12".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    drive_until(&mut bob_rx, &mut bob_store, now, |s, _| s.timeline(general).unwrap().items().len() == 13).await;

    let expected: Vec<String> = (0..13).map(|i| format!("msg-{i}")).collect();
    assert_eq!(channel_texts(&bob_store, general), expected);
    drop(bob_gw);
}

/// Exercises `Update::Reload` on a pruned log and `Update::SignedOut` after signing out.
#[sqlx::test(migrations = "../rivet-server/migrations")]
async fn sign_out_and_pruned_log_stop_the_gateway(db: PgPool) {
    let server = serve(db.clone()).await;
    let base = api_for(server);
    let session = base.call(SignUp { email: "ada@example.com".into(), name: "Ada".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    let account = base.with_token(session.token);
    let ws = account.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let api = account.with_workspace(ws.workspace.id);
    let boot = api.call(Boot {}).await.unwrap();
    let general = boot.channels.iter().find(|c| c.channel.name == "general").unwrap().channel.id;

    // Pruning the event log triggers Reload and stops the gateway.
    let posted = api
        .call(Post {
            channel: general,
            text: "hello".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    sqlx::query("delete from events where seq <= $1").bind(posted.seq).execute(&db).await.unwrap();
    let (_gw, mut rx) = gateway::connect(api.clone(), EventSeq::ZERO);
    assert_eq!(timeout(Duration::from_secs(5), rx.recv()).await.unwrap(), Some(Update::Connecting));
    assert_eq!(timeout(Duration::from_secs(5), rx.recv()).await.unwrap(), Some(Update::Reload));
    assert_eq!(timeout(Duration::from_secs(5), rx.recv()).await.unwrap(), None);

    // Signing out causes gateway upgrade to fail with 401 -> SignedOut and stop retrying.
    api.call(SignOut {}).await.unwrap();
    let (_gw, mut rx) = gateway::connect(api, posted.seq);
    assert_eq!(timeout(Duration::from_secs(5), rx.recv()).await.unwrap(), Some(Update::Connecting));
    assert!(matches!(
        timeout(Duration::from_secs(5), rx.recv()).await.unwrap(),
        Some(Update::SignedOut(err)) if err.code == ErrorCode::Unauthenticated
    ));
    assert_eq!(timeout(Duration::from_secs(5), rx.recv()).await.unwrap(), None);
}

/// Exercises delivering a stale `messages.history` page after live edits and posts have arrived.
#[sqlx::test(migrations = "../rivet-server/migrations")]
async fn history_arriving_after_live_events_replays_them(db: PgPool) {
    let server = serve(db).await;
    let base = api_for(server);
    let now = Timestamp::from_second(1_700_000_000).unwrap();

    let ada_session =
        base.call(SignUp { email: "ada@example.com".into(), name: "Ada".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    let ada_account = base.with_token(ada_session.token);
    let ws = ada_account.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
    let ada_api = ada_account.with_workspace(ws.workspace.id);
    let invite = ada_api.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();

    let bob_session =
        base.call(SignUp { email: "bob@example.com".into(), name: "Bob".into(), password: Secret::new(PASSWORD) }).await.unwrap();
    let bob_account = base.with_token(bob_session.token);
    let bob_ws = bob_account.call(AcceptInvite { code: invite.code }).await.unwrap();
    let bob_api = bob_account.with_workspace(bob_ws.workspace.id);

    let boot = bob_api.call(Boot {}).await.unwrap();
    let general = boot.channels.iter().find(|c| c.channel.name == "general").unwrap().channel.id;
    let mut bob_store = Store::new(boot).unwrap();
    let (bob_gw, mut bob_rx) = gateway::connect(bob_api.clone(), bob_store.seq());
    drive_until(&mut bob_rx, &mut bob_store, now, |_, u| matches!(u, Update::Online { .. })).await;

    let first = ada_api
        .call(Post {
            channel: general,
            text: "first".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    drive_until(&mut bob_rx, &mut bob_store, now, |s, _| s.seq() >= first.seq).await;

    // Fetch history BEFORE the edit and second message happen, then delay delivering it to `bob_store`
    // until after those live events arrive over the gateway.
    let req = History { channel: general, thread: None, from: Anchor::Latest, limit: 50 };
    let page = bob_api.call(req.clone()).await.unwrap();
    assert!(page.seq >= first.seq);

    ada_api.call(Edit { message: first.id, text: "first edited".into(), blocks: None }).await.unwrap();
    let second = ada_api
        .call(Post {
            channel: general,
            text: "second".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    drive_until(&mut bob_rx, &mut bob_store, now, |s, _| s.seq() >= second.seq).await;

    // Now the earlier history page arrives; `add_page` replays the edit and second message cleanly.
    bob_store.add_page(req, page);
    assert_eq!(channel_texts(&bob_store, general), ["first edited", "second"]);
    drop(bob_gw);
}
