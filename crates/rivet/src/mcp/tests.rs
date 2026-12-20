//! The window enforces permissions independently of the protocol.
use super::*;
use crate::backend::Backend;
use crate::demo;
use serde_json::json;

/// A forged queue entry cannot change preferences or read while MCP is off.
#[test]
fn refuse_at_window() {
    let (mut app, wait) = enabled();
    app.agents.book.grants.push((peer(&wait).agent, Level::Act));
    for (enabled, name) in [(false, "preferences.get"), (true, "preferences.set_mcp"), (true, "imports.upload")] {
        app.preferences.mcp = enabled;
        let (reply, mut rx) = oneshot::channel();
        run(
            &mut app,
            Job {
                key: None,
                given: None,
                subscription: None,
                peer: peer(&wait),
                spec: actions::find(name).unwrap(),
                arguments: json!({"enabled":false}),
                reply,
                waiting: Arc::downgrade(&wait),
            },
            None,
        );
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        assert_eq!(app.preferences.mcp, enabled);
    }
}

/// A burst of three calls must leave work for the next frame.
#[test]
fn frame_budget() {
    let mut app = demo::app(Backend::null());
    let (control, changes) = watch::channel(None);
    let mut service = Service { control, jobs: None, pending: Vec::new(), rate: Default::default() };
    service.set_enabled(true);
    let jobs = changes.borrow().clone().unwrap();
    app.mcp = Some(service);
    app.preferences.mcp = true;
    let wait = Arc::new(Wait { window: Default::default() });
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    let mut answers = Vec::new();
    for _ in 0..3 {
        let (reply, rx) = oneshot::channel();
        answers.push(rx);
        let job = Job {
            key: None,
            given: None,
            subscription: None,
            peer: peer(&wait),
            spec: actions::find("preferences.get").unwrap(),
            arguments: json!({}),
            reply,
            waiting: Arc::downgrade(&wait),
        };
        assert!(jobs.try_send(Request::Call(Box::new(job))).is_ok());
    }
    poll(&mut app, &mut rune::Tx::default());
    assert!(answers[0].try_recv().unwrap().is_ok());
    assert!(answers[1].try_recv().unwrap().is_ok());
    assert_eq!(answers[2].try_recv(), Err(oneshot::error::TryRecvError::Empty));
    poll(&mut app, &mut rune::Tx::default());
    assert!(answers[2].try_recv().unwrap().is_ok());
}

/// Downloads require write access. Exercise cancellation through the typed action directly.
#[test]
fn cancelled_wait_stops_download() {
    let mut app = demo::app(Backend::null());
    let (control, _) = watch::channel(None);
    app.mcp = Some(Service { control, jobs: None, pending: Vec::new(), rate: Default::default() });
    app.preferences.mcp = true;
    let file = rivet_core::samples::file().id;
    let action = actions::files::DownloadFile { file, name: None, dest_dir: Some(".".into()), expected_size: None };
    actions::run(&mut app, action, |_| {});
    let pending = app.backend.take_download_for(file).unwrap();
    let wait = Arc::new(Wait { window: Default::default() });
    let (job, _) = job(&wait, "preferences.get", json!({}));
    let target = Target::current(&app);
    app.mcp.as_mut().unwrap().pending.push(Pending {
        page: Default::default(),
        id: Some(app.actions.last_id()),
        job,
        target,
        level: Level::Read,
        _cancel: watch::channel(()).0,
        result: oneshot::channel().1,
    });
    poll(&mut app, &mut rune::Tx::default());
    assert!(pending.is_cancelled());
}

/// Hold the simulated socket open separately from the request.
pub(super) fn peer(wait: &Arc<Wait>) -> Peer {
    Peer { stream: Arc::downgrade(wait), agent: Agent { name: "Assistant".into(), program: "/opt/assistant".into() } }
}

/// A request with a receiver that the test can drop to simulate cancellation.
pub(super) fn job(wait: &Arc<Wait>, name: &str, arguments: Value) -> (Job, oneshot::Receiver<Result<Value, ActionError>>) {
    let (reply, rx) = oneshot::channel();
    (
        Job {
            key: None,
            given: None,
            subscription: None,
            peer: peer(wait),
            spec: actions::find(name).unwrap(),
            arguments,
            reply,
            waiting: Arc::downgrade(wait),
        },
        rx,
    )
}

/// Create a real bounded queue without starting a listener.
pub(super) fn enabled() -> (App, Arc<Wait>) {
    let mut app = demo::app(Backend::null());
    let (control, _) = watch::channel(None);
    app.mcp = Some(Service { control, jobs: None, pending: vec![], rate: Default::default() });
    actions::run(&mut app, actions::preferences::SetMcp { enabled: true }, |_| {});
    (app, Arc::new(Wait { window: Default::default() }))
}

/// Every effect needs a decision at each level, including effects outside the current catalog.
#[test]
fn levels() {
    use Decision::{Allow, Confirm, Refuse};
    for (level, read, write, sensitive) in [
        (Level::Blocked, Refuse, Refuse, Refuse),
        (Level::Read, Allow, Refuse, Refuse),
        (Level::Ask, Allow, Confirm, Confirm),
        (Level::Act, Allow, Allow, Confirm),
    ] {
        assert_eq!(level.decide(Effect::Read), read);
        for effect in [Effect::Send, Effect::Write, Effect::Window] {
            assert_eq!(level.decide(effect), write);
        }
        for effect in [Effect::Destroy, Effect::Access] {
            assert_eq!(level.decide(effect), sensitive);
        }
        assert_eq!(level.decide(Effect::Local), Refuse);
    }
    let spec = actions::find("messages.send").unwrap();
    assert_eq!(spec.effect_for(&json!({"files":[rivet_core::FileId::new()]})), Effect::Access);
}

/// Neither discovery nor a forged request can expose these controls.
#[test]
fn private_controls() {
    for name in [
        "preferences.set_mcp",
        "updates.check",
        "updates.download",
        "updates.install",
        "updates.set_channel",
        "agents.set_download_folder",
        "agents.permissions",
        "agents.hide",
        "agents.stop",
        "agents.approve",
        "accounts.signIn",
        "accounts.signUp",
        "accounts.requestPasswordReset",
        "accounts.resetPassword",
        "accounts.changePassword",
        "accounts.startTwoFactor",
        "accounts.verifyTwoFactor",
        "accounts.confirmTwoFactor",
        "accounts.disableTwoFactor",
        "accounts.recoveryCodes",
    ] {
        assert!(actions::find(name).is_none_or(|spec| !allowed(spec) && Level::Act.decide(spec.effect) == Decision::Refuse), "{name}");
    }
    for action in actions::ACTIONS {
        if action.name.starts_with("updates.") || action.name.starts_with("agents.") {
            assert!(!allowed(action));
            assert_eq!(Level::Act.decide(action.effect), Decision::Refuse);
        }
    }
}

/// A stale press, timeout or Escape cannot grant access to the next call.
#[test]
fn no_answer() {
    for expire in [true, false] {
        let (mut app, wait) = enabled();
        let (request, mut rx) = job(&wait, "preferences.get", json!({}));
        run(&mut app, request, None);
        let id = app.agents.question.as_ref().unwrap().id;
        let (extra, mut rejected) = job(&wait, "preferences.get", json!({}));
        run(&mut app, extra, None);
        assert!(rejected.try_recv().unwrap().is_err());
        assert_eq!(app.agents.question.as_ref().unwrap().id, id);
        if expire {
            app.agents.question.as_mut().unwrap().deadline = Instant::now();
            poll(&mut app, &mut rune::Tx::default());
        } else {
            assert!(app.close_top(&mut rune::Tx::default()));
        }
        answer(&mut app, true);
        assert!(rx.try_recv().unwrap().is_err());
        assert!(app.agents.question.is_none());
        assert!(app.agents.book.grants.iter().all(|(_, l)| *l == Level::Blocked));
    }
}

/// A local grant survives reconnects from the same executable only.
#[test]
fn first_connection() {
    let (mut app, wait) = enabled();
    let (request, mut rx) = job(&wait, "preferences.get", json!({}));
    run(&mut app, request, None);
    assert!(app.agents.question.is_some());
    answer(&mut app, true);
    assert!(rx.try_recv().unwrap().is_ok());
    assert_eq!(app.agents.book.grant(&peer(&wait).agent), Some((0, Level::Read)));
    let mut impostor = peer(&wait).agent;
    impostor.program.push('2');
    assert!(app.agents.book.grant(&impostor).is_none());
    assert!(!policy::plain("name\u{202e}", 80));
    assert!(!policy::plain(&"x".repeat(81), 80));
}

/// Stop closes the old queue and cancels the outstanding backend callback.
#[test]
fn stop() {
    let (mut app, wait) = enabled();
    app.agents.book.grants.push((peer(&wait).agent, Level::Act));
    let sender = app.mcp.as_ref().unwrap().control.borrow().clone().unwrap();
    let (request, mut rx) = job(&wait, "files.list", json!({}));
    run(&mut app, request, None);
    assert_eq!(app.mcp.as_ref().unwrap().pending.len(), 1);
    actions::run(&mut app, actions::preferences::SetMcp { enabled: false }, |_| {});
    assert!(app.mcp.as_ref().unwrap().pending.is_empty());
    assert!(rx.try_recv().is_err());
    actions::run(&mut app, actions::preferences::SetMcp { enabled: true }, |_| {});
    assert!(sender.try_send(Request::Connect(peer(&wait))).is_err());
}

/// Waiting for permission cannot pin an old view of the workspace.
#[test]
fn changed_while_waiting() {
    let (mut app, wait) = enabled();
    let channel = app.home.as_ref().unwrap().store.channels().next().unwrap().channel.id;
    let before = app.backend.pending_count("messages.history");
    let (request, mut rx) = job(&wait, "messages.history", json!({"channel":channel}));
    run(&mut app, request, None);
    app.agents.book.channels.insert(channel);
    answer(&mut app, true);
    assert_eq!(rx.try_recv().unwrap(), Err(missing()));
    assert_eq!(app.backend.pending_count("messages.history"), before);
}

/// Each read with a channel argument fails before dispatch, including noncanonical UUID spellings.
#[test]
fn direct_reads() {
    let (mut app, wait) = enabled();
    let channel = app.home.as_ref().unwrap().store.channels().next().unwrap().channel.id;
    app.agents.book.channels.insert(channel);
    app.agents.book.grants.push((peer(&wait).agent, Level::Act));
    for spec in actions::ACTIONS.iter().filter(|s| s.effect == Effect::Read) {
        let (input, _) = (spec.schemas)();
        if json!(input)["properties"].get("channel").is_some() {
            let (request, mut rx) = job(&wait, spec.name, json!({"channel":channel.0.simple().to_string()}));
            run(&mut app, request, None);
            assert_eq!(rx.try_recv().unwrap(), Err(missing()), "{}", spec.name);
        }
    }
    let (list, mut rx) = job(&wait, "channels.list", json!({}));
    run(&mut app, list, None);
    let counts = app.backend.take_call("channels.unreadCounts").unwrap();
    let rows: Vec<_> = counts.request["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| json!({"channel":id,"last_read":0,"mentions":0,"unread":0}))
        .collect();
    counts.deliver(&mut app, Ok(rows));
    poll(&mut app, &mut rune::Tx::default());
    let result = rx.try_recv().unwrap().unwrap();
    assert!(!result.to_string().contains(&channel.to_string()));
    assert!(!result["channels"].as_array().unwrap().is_empty());
}

/// A hidden row must not leave a snippet, an opaque cursor, a share or a file name behind.
#[test]
fn indirect_reads() {
    let mut book = policy::Book::default();
    let channel = rivet_core::ChannelId::new();
    let visible = rivet_core::ChannelId::new();
    let workspace = rivet_core::WorkspaceId::new();
    book.channels.insert(channel);
    book.workspaces.insert(workspace);
    let file = rivet_core::FileId::new();
    for (key, row) in [
        ("channels", json!({"channel":{"id":channel}})),
        ("threads", json!({"root":{"channel":channel}})),
        ("hits", json!({"message":{"channel":channel}})),
        ("hits", json!({"channel":{"id":channel},"file":{"id":file}})),
        ("items", json!({"message":{"channel":channel}})),
        ("messages", json!({"forwarded":{"channel":channel}})),
        ("drafts", json!({"channel":channel})),
        ("reminders", json!({"channel":channel})),
        ("pins", json!({"channel":channel})),
        ("webhooks", json!({"channel":channel})),
        ("expansions", json!({"channel":channel})),
        ("activity", json!({"channel":channel})),
        ("workspaces", json!({"workspace":{"id":workspace}})),
        ("messages", json!({"url":format!("rivet://workspaces/{workspace}/channels/{channel}")})),
    ] {
        let output = book.visible(json!({(key):[row],"next":"opaque"})).unwrap();
        assert_eq!(output[key], json!([]), "{key}");
        assert!(output["next"].is_null());
    }
    assert!(book.visible(json!({"items":[],"next":channel})).unwrap()["next"].is_null());
    let output = book
        .visible(json!({"files":[{"id":file}],"shares":[{"file":file,"channel":channel}],
        "custom":[{"channels":[channel,visible]}],"current":workspace}))
        .unwrap();
    assert_eq!(output["files"], json!([]));
    assert_eq!(output["shares"], json!([]));
    assert_eq!(output["custom"][0]["channels"], json!([visible]));
    assert!(output["current"].is_null());
}

/// The history stores identifiers only and retains at most 100 results.
#[test]
fn bounded_history() {
    let (mut app, wait) = enabled();
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    let marker = uuid::Uuid::new_v4().to_string();
    for _ in 0..102 {
        let (request, mut rx) = job(&wait, "preferences.get", json!({"extra":marker}));
        run(&mut app, request, None);
        assert!(rx.try_recv().unwrap().is_ok());
    }
    assert_eq!(app.agents.book.history.len(), 100);
    assert!(!serde_json::to_string(&app.agents.book.history).unwrap().contains(&marker));
}

/// An excluded workspace has no open marker, and no workspace action can dispatch.
#[test]
fn hidden_workspace() {
    let (mut app, wait) = enabled();
    let workspace = app.home.as_ref().unwrap().store.workspace().id;
    app.agents.book.workspaces.insert(workspace);
    app.agents.book.grants.push((peer(&wait).agent, Level::Act));
    for spec in actions::ACTIONS.iter().filter(|spec| allowed(spec)) {
        let (request, mut rx) = job(&wait, spec.name, json!({}));
        run(&mut app, request, None);
        let result = rx.try_recv().unwrap();
        match spec.name {
            "workspaces.list" => {
                let data = result.unwrap();
                assert!(data["current"].is_null());
                assert!(!data.to_string().contains(&workspace.to_string()));
                assert!(!data["workspaces"].as_array().unwrap().is_empty());
            }
            "preferences.get" => assert!(result.is_ok()),
            _ => assert_eq!(result, Err(missing()), "{}", spec.name),
        }
    }
}

/// Applies the choice of an owner, as the server announces it.
fn owners_choose(app: &mut App, local_agents: bool) {
    let store = &app.home.as_ref().unwrap().store;
    let mut workspace = store.workspace().clone();
    workspace.settings.local_agents = local_agents;
    let seq = rivet_core::EventSeq(store.seq().0 + 1);
    let event = rivet_core::Event::WorkspaceUpdated { workspace };
    app.apply(rivet_client::gateway::Update::Event { seq, event });
}

/// Owners close a workspace to agents at any level, also for a call that already waits for its answer.
#[test]
fn owners_turn_agents_off() {
    let (mut app, wait) = enabled();
    let workspace = app.home.as_ref().unwrap().store.workspace().id;
    app.agents.book.grants.push((peer(&wait).agent, Level::Act));
    let call = |app: &mut App, name: &str, arguments: Value| {
        let (request, rx) = job(&wait, name, arguments);
        run(app, request, None);
        rx
    };
    // No agent can touch the setting, also while it may use the workspace.
    for choice in [true, false] {
        let mut refused = call(&mut app, "workspaces.update_settings", json!({"local_agents":choice}));
        assert_eq!(refused.try_recv().unwrap().unwrap_err().code, ActionErrorCode::NotAllowed);
        assert_eq!(app.backend.pending_count("workspaces.updateSettings"), 0);
    }
    let channel = app.home.as_ref().unwrap().channel().unwrap().id;
    let mut waiting = call(&mut app, "messages.history", json!({"channel":channel}));
    assert!(waiting.try_recv().is_err());

    owners_choose(&mut app, false);
    poll(&mut app, &mut rune::Tx::default());
    assert_eq!(waiting.try_recv().unwrap(), Err(missing()));
    for (name, arguments) in [("channels.list", json!({})), ("messages.send", json!({"channel":"#general","text":"a"}))] {
        let error = call(&mut app, name, arguments).try_recv().unwrap().unwrap_err();
        assert_eq!(error.code, ActionErrorCode::NotAllowed, "{name}");
        assert!(error.message.contains("owner"), "{name}: {}", error.message);
    }
    let listed = call(&mut app, "workspaces.list", json!({})).try_recv().unwrap().unwrap();
    assert!(!listed.to_string().contains(&workspace.to_string()));

    // The person's own choice comes first, and an agent learns nothing about it.
    app.agents.book.workspaces.insert(workspace);
    assert_eq!(call(&mut app, "channels.list", json!({})).try_recv().unwrap(), Err(missing()));
    app.agents.book.workspaces.clear();

    // The choice still counts after the person leaves the workspace, when no more events arrive.
    let home = app.home.take();
    let listed = call(&mut app, "workspaces.list", json!({})).try_recv().unwrap().unwrap();
    assert!(!listed.to_string().contains(&workspace.to_string()));
    app.home = home;

    owners_choose(&mut app, true);
    // The call now waits for the server. A refusal would come at once.
    assert!(call(&mut app, "channels.list", json!({})).try_recv().is_err());
    let listed = call(&mut app, "workspaces.list", json!({})).try_recv().unwrap().unwrap();
    assert!(listed.to_string().contains(&workspace.to_string()));
}

/// A test says who connected last and what that agent may do, or why it could not connect.
#[tokio::test]
async fn a_test_names_the_last_agent() {
    let (mut app, wait) = enabled();
    let says = |app: &App, words: &str| {
        let found = report(app);
        assert!(found.ready && found.message.contains(words), "{}", found.message);
    };
    says(&app, "No agent has connected");
    let agent = peer(&wait);
    connect(&mut app, &agent);
    says(&app, "waits for your answer");
    answer(&mut app, true);
    for (level, words) in
        [(Level::Read, "only read"), (Level::Ask, "asks before"), (Level::Act, "make changes"), (Level::Blocked, "blocked")]
    {
        app.agents.book.grants[0].1 = level;
        says(&app, words);
    }
    owners_choose(&mut app, false);
    // Only the person at the window learns this. Any program can ask for the other report.
    let owners = "An owner turned agents off";
    assert!(!report(&app).message.contains(owners));
    assert!(setup::local_report(&app).message.contains(owners));

    // The terminal gets the same report over the stream, also for a blocked agent.
    let (control, changes) = watch::channel(None);
    let mut service = Service { control, jobs: None, pending: Vec::new(), rate: Default::default() };
    service.set_enabled(true);
    let jobs = changes.borrow().clone().unwrap();
    app.mcp = Some(service);
    jobs.try_send(Request::Refused(setup::TOO_MANY)).unwrap();
    let dispatch = Dispatch { jobs, window: Default::default(), program: "/opt/test".into(), stream: wait };
    let mut output = Vec::new();
    let request = protocol::check_request();
    let serve = protocol::serve(request.as_bytes(), &mut output, Some(dispatch));
    let window = async {
        // Each turn of the loop is one frame. The other task sends its question between two frames.
        loop {
            poll(&mut app, &mut rune::Tx::default());
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        result = serve => result.unwrap(),
        () = window => {}
    }
    let found = protocol::check_result(std::str::from_utf8(&output).unwrap()).unwrap();
    assert!(found.ready && found.message.contains(setup::TOO_MANY), "{}", found.message);
    assert_eq!(found, report(&app));

    actions::run(&mut app, actions::preferences::SetMcp { enabled: false }, |_| {});
    let (sent, off) = std::sync::mpsc::channel();
    actions::run(&mut app, actions::agents::TestConnection {}, move |found| sent.send(found.unwrap()).unwrap());
    assert!(!off.try_recv().unwrap().ready);
}

/// A request for the items of a list names only the list, so its channel must be known first.
#[test]
fn hidden_lists() {
    use rivet_core::lists::{ListAccess, WorkList};
    let (mut app, wait) = enabled();
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    let home = app.home.as_ref().unwrap();
    let (hidden, owner) = (home.store.channels().next().unwrap().channel.id, home.store.me().id);
    app.agents.book.channels.insert(hidden);
    for (channel, shown) in [(Some(hidden), false), (None, true)] {
        let list = WorkList {
            id: rivet_core::ListId::new(),
            name: String::new(),
            emoji: None,
            description: String::new(),
            owner,
            channel,
            archived: false,
            created_at: app.now,
            updated_at: app.now,
        };
        let items = json!({"list": list.id});
        let (request, mut rx) = job(&wait, "lists.list_items", items.clone());
        run(&mut app, request, None);
        assert_eq!(rx.try_recv().unwrap(), Err(missing()), "an unknown list cannot be read");

        let (request, mut rx) = job(&wait, "lists.list", json!({}));
        run(&mut app, request, None);
        let page = json!({"lists":[{"list":list,"access":ListAccess::View}],"next":null,"seq":1});
        app.backend.take_call("lists.list").unwrap().deliver(&mut app, Ok(page));
        poll(&mut app, &mut rune::Tx::default());
        assert_eq!(rx.try_recv().unwrap().unwrap()["lists"].as_array().unwrap().len(), usize::from(shown));

        let (request, mut rx) = job(&wait, "lists.list_items", items);
        run(&mut app, request, None);
        assert_eq!(app.backend.take_call("lists.listItems").is_some(), shown);
        if !shown {
            assert_eq!(rx.try_recv().unwrap(), Err(missing()));
        }
    }
}

/// A canvas in a hidden conversation stays closed, whichever request names it.
#[test]
fn hidden_canvases() {
    let (mut app, wait) = enabled();
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    let home = app.home.as_ref().unwrap();
    let (hidden, owner) = (home.store.channels().next().unwrap().channel.id, home.store.me().id);
    app.agents.book.channels.insert(hidden);
    for (channel, shown) in [(json!(hidden), false), (Value::Null, true)] {
        let canvas = rivet_core::CanvasId::new();
        let row = json!({"id":canvas,"channel":channel,"owner":owner,"title":"","seq":1,
            "created_at":app.now,"updated_at":app.now,"updated_by":owner});
        let comments = json!({"canvas":canvas,"include_resolved":true});
        let (request, mut rx) = job(&wait, "canvases.list_comments", comments.clone());
        run(&mut app, request, None);
        assert_eq!(rx.try_recv().unwrap(), Err(missing()), "an unknown canvas cannot be read");

        let (request, mut rx) = job(&wait, "canvases.list", json!({}));
        run(&mut app, request, None);
        app.backend.take_call("canvases.list").unwrap().deliver(&mut app, Ok(json!({"canvases":[row],"next":null})));
        poll(&mut app, &mut rune::Tx::default());
        assert_eq!(rx.try_recv().unwrap().unwrap()["canvases"].as_array().unwrap().len(), usize::from(shown));

        let (request, _rx) = job(&wait, "canvases.list_comments", comments);
        run(&mut app, request, None);
        assert_eq!(app.backend.take_call("canvases.comments").is_some(), shown);
    }
}

/// Losing a private channel or a list in flight blocks item, comment and metadata replies,
/// even when no channel is excluded.
#[test]
fn list_reads_fail_when_access_ends_in_flight() {
    use rivet_client::gateway::Update;
    use rivet_core::channel::ChannelKind;
    use rivet_core::lists::{ListAccess, WorkList};
    use rivet_core::{Event, EventSeq, ListId, ListItemId, samples};

    let (mut app, wait) = enabled();
    app.backend.clear_pending();
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    assert!(app.agents.book.channels.is_empty());

    // Add a private channel so leaving it removes channel access cleanly.
    let mut private = samples::channel();
    private.id = rivet_core::ChannelId::new();
    private.kind = ChannelKind::Private;
    let private_id = private.id;
    let next_seq = |app: &App| EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.apply(Update::Event { seq: next_seq(&app), event: Event::ChannelJoined { entry: samples::channel_entry(private) } });

    let owner = app.home.as_ref().unwrap().store.me().id;
    let now = app.now;
    let make_list = move |channel| WorkList {
        id: ListId::new(),
        name: String::new(),
        emoji: None,
        description: String::new(),
        owner,
        channel,
        archived: false,
        created_at: now,
        updated_at: now,
    };

    // First-use `lists.get` succeeds and teaches the owning channel, which is then bound to
    // subsequent item and comment targets even with no excluded channels.
    let channel_list = make_list(Some(private_id));
    let (get_req, mut get_rx) = job(&wait, "lists.get", json!({"list": channel_list.id}));
    run(&mut app, get_req, None);
    let detail = json!({"list": channel_list, "access": ListAccess::View, "fields": [], "views": [], "seq": 1});
    app.backend.take_call("lists.get").unwrap().deliver(&mut app, Ok(detail));
    poll(&mut app, &mut rune::Tx::default());
    assert!(get_rx.try_recv().unwrap().is_ok());

    let item_args = json!({"list": channel_list.id});
    let comment_args = json!({"list": channel_list.id, "item": ListItemId::new()});
    let target = app.agents.book.target(&app, actions::find("lists.list_items").unwrap(), &item_args).unwrap();
    assert_eq!(target.channel, Some(private_id));

    let (items_req, mut items_rx) = job(&wait, "lists.list_items", item_args);
    let (comments_req, mut comments_rx) = job(&wait, "lists.list_comments", comment_args);
    run(&mut app, items_req, None);
    run(&mut app, comments_req, None);
    let items_call = app.backend.take_call("lists.listItems").unwrap();
    let comments_call = app.backend.take_call("lists.listComments").unwrap();

    // First-use `lists.get` on another list in the same private channel starts before removal.
    let late_list = make_list(Some(private_id));
    let (late_get_req, mut late_get_rx) = job(&wait, "lists.get", json!({"list": late_list.id}));
    run(&mut app, late_get_req, None);
    let late_get_call = app.backend.take_call("lists.get").unwrap();

    // Removing the user from the private channel revokes all three in-flight reads.
    app.apply(Update::Event { seq: next_seq(&app), event: Event::ChannelLeft { channel: private_id } });
    items_call.deliver(&mut app, Ok(json!({"items": [], "next": null, "seq": 1})));
    comments_call.deliver(&mut app, Ok(json!({"comments": [], "next": null, "seq": 1})));
    late_get_call.deliver(&mut app, Ok(json!({"list": late_list, "access": ListAccess::View, "fields": [], "views": [], "seq": 1})));
    poll(&mut app, &mut rune::Tx::default());
    assert_eq!(items_rx.try_recv().unwrap(), Err(missing()));
    assert_eq!(comments_rx.try_recv().unwrap(), Err(missing()));
    assert_eq!(late_get_rx.try_recv().unwrap(), Err(missing()));

    // With no excluded channels, an unknown standalone list still works directly by ID,
    // and removing the list in flight blocks its late answer.
    let standalone = make_list(None);
    let (direct_req, mut direct_rx) = job(&wait, "lists.list_items", json!({"list": standalone.id}));
    run(&mut app, direct_req, None);
    app.backend.take_call("lists.listItems").unwrap().deliver(&mut app, Ok(json!({"items": [], "next": null, "seq": 1})));
    poll(&mut app, &mut rune::Tx::default());
    assert!(direct_rx.try_recv().unwrap().is_ok());

    let (removed_req, mut removed_rx) = job(&wait, "lists.list_items", json!({"list": standalone.id}));
    run(&mut app, removed_req, None);
    let removed_call = app.backend.take_call("lists.listItems").unwrap();
    app.apply(Update::Event { seq: next_seq(&app), event: Event::ListRemoved { list: standalone.id } });
    removed_call.deliver(&mut app, Ok(json!({"items": [], "next": null, "seq": 1})));
    poll(&mut app, &mut rune::Tx::default());
    assert_eq!(removed_rx.try_recv().unwrap(), Err(missing()));
}

/// Two first reads of one list both succeed, though the first answer names its channel.
#[test]
fn simultaneous_first_list_reads() {
    let (mut app, wait) = enabled();
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    let home = app.home.as_ref().unwrap();
    let (channel, owner) = (home.store.channels().next().unwrap().channel.id, home.store.me().id);
    let list = rivet_core::ListId::new();
    let (get, mut get_rx) = job(&wait, "lists.get", json!({"list": list}));
    let (items, mut items_rx) = job(&wait, "lists.list_items", json!({"list": list}));
    run(&mut app, get, None);
    run(&mut app, items, None);
    let detail = json!({"list":{"id":list,"name":"","emoji":null,"description":"","owner":owner,"channel":channel,
        "archived":false,"created_at":app.now,"updated_at":app.now},"access":"view","fields":[],"views":[],"seq":1});
    app.backend.take_call("lists.get").unwrap().deliver(&mut app, Ok(detail));
    poll(&mut app, &mut rune::Tx::default());
    assert!(get_rx.try_recv().unwrap().is_ok());
    app.backend.take_call("lists.listItems").unwrap().deliver(&mut app, Ok(json!({"items":[],"next":null,"seq":1})));
    poll(&mut app, &mut rune::Tx::default());
    assert!(items_rx.try_recv().unwrap().is_ok());
}

/// The window filters real deferred results, including snippets and file metadata.
#[test]
fn hidden_while_running() {
    let (mut app, wait) = enabled();
    let channel = rivet_core::samples::channel();
    let file = rivet_core::samples::file();
    let message = rivet_core::MessageId::new();
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    for (action, arguments, page, key) in [
        ("search.quick", json!({"text":"a"}), json!({"channels":[{"channel":channel,"joined":true}],"members":[]}), "channels"),
        ("channels.browse", json!({}), json!({"channels":[{"channel":channel,"joined":true}],"next":channel.name}), "channels"),
        (
            "files.list",
            json!({}),
            json!({"files":[file],"shares":[{"file":file.id,"channel":channel.id,"message":message}],"next":file.id}),
            "files",
        ),
        (
            "search.files",
            json!({"query":"a"}),
            json!({"hits":[{"file":file,"channel":channel,"message":message,
            "excerpt":{"text":"","highlights":[]}}],"next":null}),
            "hits",
        ),
    ] {
        app.agents.book.channels.clear();
        let (request, mut rx) = job(&wait, action, arguments);
        run(&mut app, request, None);
        app.agents.book.channels.insert(channel.id);
        app.backend.take_call(action).unwrap().deliver(&mut app, Ok(page));
        poll(&mut app, &mut rune::Tx::default());
        let data = rx.try_recv().unwrap().unwrap();
        assert_eq!(data[key], json!([]), "{action}");
        assert!(data["next"].is_null());
        assert!(!data.to_string().contains(&channel.id.to_string()));
        assert!(!data.to_string().contains(&file.id.to_string()));
    }
}

/// The workspace total cannot reveal activity in excluded threads.
#[test]
fn thread_counts() {
    let mut book = policy::Book::default();
    let hidden = rivet_core::ChannelId::new();
    let visible = rivet_core::ChannelId::new();
    book.channels.insert(hidden);
    let row = json!({"channel":{"id":visible},"unread":2});
    let data = book.visible(json!({"threads":[row,{"channel":{"id":hidden},"unread":1}],"unread_threads":3})).unwrap();
    assert_eq!(data["threads"], json!([row]));
    assert_eq!(data["unread_threads"], 1);
    let data = book.visible(json!({"thread":row,"unread_threads":3})).unwrap();
    assert_eq!(data["unread_threads"], 1);
}

/// A question keeps the whole body and destination or it cannot be approved.
#[test]
fn complete_preview() {
    let (app, wait) = enabled();
    let home = app.home.as_ref().unwrap();
    let channel = &home.store.channels().next().unwrap().channel;
    let marker = uuid::Uuid::new_v4().simple().to_string().repeat(370);
    let (mut request, _) = job(&wait, "messages.send", json!({"channel":channel.id,"text":marker}));
    let target = app.agents.book.target(&app, request.spec, &request.arguments).unwrap();
    let preview = policy::describe(&app, target, &request).unwrap();
    assert!(preview.contains(&marker));
    assert!(preview.contains(&home.channel_title(channel)));
    request.arguments["text"] = json!("\u{2067}");
    assert!(policy::describe(&app, target, &request).is_none());
    request.arguments["text"] = json!("x".repeat(33_000));
    assert!(policy::describe(&app, target, &request).is_none());
}

/// A refusal survives a restart. No MCP endpoint or API request is necessary.
#[test]
fn remembered_refusal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("agents.json");
    let (mut app, wait) = enabled();
    app.agents = Agents::load(Some(path.clone()));
    connect(&mut app, &peer(&wait));
    answer(&mut app, false);
    drop(std::mem::take(&mut app.agents));
    app.agents = Agents::load(Some(path));
    let (request, mut rx) = job(&wait, "preferences.get", json!({}));
    run(&mut app, request, None);
    assert_eq!(rx.try_recv().unwrap(), Err(missing()));
    assert!(app.agents.question.is_none());
}

/// A download requires a visible share, permission to write and a folder that only the person chooses.
#[test]
fn confined_agent_download() {
    let (mut app, wait) = enabled();
    let home = app.home.as_mut().unwrap();
    let channel = home.channel().unwrap().id;
    let file = rivet_core::FileId::new();
    home.files.record_origin(file, crate::files::FileOrigin { channel, message: rivet_core::MessageId::new(), thread: None, seq: None });
    let args = json!({"file":file,"name":"report.pdf"});
    let download = |app: &mut App, arguments| {
        let (job, rx) = job(&wait, "files.download", arguments);
        run(app, job, None);
        rx
    };
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    assert_eq!(download(&mut app, args.clone()).try_recv().unwrap(), Err(refused(Level::Read)));
    assert!(app.agents.question.is_none());
    app.agents.book.grants[0].1 = Level::Act;
    assert_eq!(download(&mut app, args.clone()).try_recv().unwrap().unwrap_err().code, actions::ActionErrorCode::DownloadFolder);
    let dir = tempfile::tempdir().unwrap();
    app.agents.book.download_folder = Some(dir.path().into());
    let mut supplied = args.clone();
    supplied["dest_dir"] = json!(".");
    assert!(download(&mut app, supplied).try_recv().unwrap().is_err());
    app.agents.book.channels.insert(channel);
    assert_eq!(download(&mut app, args.clone()).try_recv().unwrap(), Err(missing()));
    // A second share in a visible channel permits the download without exposing the first.
    let home = app.home.as_mut().unwrap();
    let other = home.store.channels().find(|row| row.channel.id != channel).unwrap().channel.id;
    home.files
        .record_origin(file, crate::files::FileOrigin { channel: other, message: rivet_core::MessageId::new(), thread: None, seq: None });
    app.agents.book.grants[0].1 = Level::Ask;
    let mut result = download(&mut app, args.clone());
    assert!(app.backend.take_download_for(file).is_none());
    answer(&mut app, true);
    let pending = app.backend.take_download_for(file).unwrap();
    assert_eq!(pending.dest_dir, dir.path());
    pending.finish(&mut app, Ok(dir.path().join("report.pdf")), None);
    poll(&mut app, &mut rune::Tx::default());
    assert_eq!(result.try_recv().unwrap().unwrap(), json!({"file":file}));
    let (input, output) = (actions::find("files.download").unwrap().schemas)();
    assert!(input.get("properties").unwrap().get("dest_dir").is_none());
    assert!(!json!(output).to_string().contains("\"path\""));
    let (get, mut prefs) = job(&wait, "preferences.get", json!({}));
    run(&mut app, get, None);
    assert!(!prefs.try_recv().unwrap().unwrap().to_string().contains(&dir.path().display().to_string()));
    let persisted = serde_json::to_value(&app.agents.book).unwrap();
    let restored: policy::Book = serde_json::from_value(persisted.clone()).unwrap();
    assert_eq!(restored.download_folder.as_deref(), Some(dir.path()));
    let mut previous = persisted;
    previous.as_object_mut().unwrap().remove("download_folder");
    assert!(serde_json::from_value::<policy::Book>(previous).unwrap().download_folder.is_none());
}

/// Channel counts and continuation offsets describe only the visible sidebar.
#[test]
fn visible_channel_offsets() {
    let (mut app, wait) = enabled();
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    let mut expected: Vec<_> = app.home.as_ref().unwrap().store.channels().map(|entry| entry.channel.id).collect();
    let hidden = expected.pop().unwrap();
    app.agents.book.channels.insert(hidden);
    let mut actual = Vec::new();
    for offset in 0..expected.len() {
        let (request, mut result) = job(&wait, "channels.list", json!({"include_archived":true,"offset":offset,"limit":1}));
        run(&mut app, request, None);
        let call = app.backend.take_call("channels.unreadCounts").unwrap();
        let ids = call.request["channels"].as_array().unwrap();
        assert_eq!(ids.len(), 1);
        assert_ne!(ids[0], json!(hidden));
        let rows = json!([{"channel":ids[0],"last_read":0,"unread":1,"mentions":0}]);
        call.deliver(&mut app, Ok(rows));
        poll(&mut app, &mut rune::Tx::default());
        let data = result.try_recv().unwrap().unwrap();
        let id: rivet_core::ChannelId = serde_json::from_value(data["channels"][0]["channel"]["id"].clone()).unwrap();
        actual.push(id);
        assert_eq!(data["next_offset"], json!((offset + 1 < expected.len()).then_some(offset + 1)));
    }
    expected.sort();
    actual.sort();
    assert_eq!(actual, expected);
}

/// Hidden and lost channels leave no search excerpts, activity totals, continuation or links.
#[test]
fn search_and_activity_pages() {
    let (mut app, wait) = enabled();
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
    let home = app.home.as_mut().unwrap();
    let channels: Vec<_> = home.store.channels().take(3).map(|e| e.channel.clone()).collect();
    let actor = home.store.me().id;
    let hidden = channels[0].id;
    let lost = channels[1].id;
    let visible = channels[2].id;
    let id = rivet_core::MessageId::new();
    let hits: Vec<_> = channels
        .iter()
        .map(|channel| {
            let mut message = rivet_core::samples::message("");
            message.channel = channel.id;
            message.id = id;
            json!({"message":message,"channel":channel,"excerpt":{"text":"","highlights":[]}})
        })
        .collect();
    let items: Vec<_> = channels
        .iter()
        .map(|channel| {
            json!({
                "channel":channel,"actor":actor,"message":id,"seq":12,"message_seq":8,"kind":"reaction","created_at":app.now,
                "thread":null,"excerpt":"","unread":true,"mention":null,"reactions":[],"file_count":0
            })
        })
        .collect();
    home.files.mark_channel_lost(lost);
    app.agents.book.channels.insert(hidden);
    for (action, args, page, key) in [
        ("search.messages", json!({"query":"a"}), json!({"hits":hits,"next":"opaque"}), "hits"),
        ("activity.list", json!({}), json!({"items":items,"last_read":0,"unread_activity":3,"seq":12,"next":"opaque"}), "items"),
    ] {
        let (request, mut result) = job(&wait, action, args);
        run(&mut app, request, None);
        app.backend.take_call(action).unwrap().deliver(&mut app, Ok(page));
        poll(&mut app, &mut rune::Tx::default());
        let data = result.try_recv().unwrap().unwrap();
        assert_eq!(data[key].as_array().unwrap().len(), 1);
        assert!(data["next"].is_null());
        let row = &data[key][0];
        assert_eq!(row["channel"]["id"], json!(visible));
        assert!(row["channel_name"].is_string());
        assert!(row["link"].as_str().unwrap().contains(&id.to_string()));
        if action == "activity.list" {
            assert!(row["actor_name"].is_string());
            assert_eq!(data["unread_activity"], 1);
            assert_eq!(app.agents.book.history[0].target.seq, Some(rivet_core::EventSeq(8)));
        }
    }
}

/// Publish a live pointer without putting a message body in the test data.
fn publish_reply(app: &mut App, channel: rivet_core::ChannelId) -> rivet_core::MessageId {
    let mut message = rivet_core::samples::message("");
    message.channel = channel;
    message.thread = Some(rivet_core::MessageId::new());
    message.id = rivet_core::MessageId::new();
    let id = message.id;
    actions::news::publish(
        app,
        &rivet_core::Event::MessagePosted {
            message,
            mentions: rivet_core::event::Mentions { everyone: true, ..Default::default() },
            nonce: None,
        },
    );
    id
}

/// Both recent and future news ignore hidden posts, even for a workspace-wide filter.
#[test]
fn hidden_news() {
    let (mut app, wait) = enabled();
    let channels: Vec<_> = app.home.as_ref().unwrap().store.channels().take(2).map(|c| c.channel.id).collect();
    let (request, mut result) = job(&wait, "news.wait", json!({"mentions":true,"replies":true}));
    run(&mut app, request, None);
    assert!(app.agents.question.is_some());
    answer(&mut app, true);
    app.agents.book.channels.insert(channels[0]);
    publish_reply(&mut app, channels[0]);
    poll(&mut app, &mut rune::Tx::default());
    assert!(matches!(result.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    let (recent, mut latest) = job(&wait, "news.wait", json!({"seconds":0}));
    run(&mut app, recent, None);
    assert!(latest.try_recv().unwrap().unwrap()["post"].is_null());
    let id = publish_reply(&mut app, channels[1]);
    poll(&mut app, &mut rune::Tx::default());
    let post = &result.try_recv().unwrap().unwrap()["post"];
    assert_eq!(post["message"], json!(id));
    assert!(post["link"].as_str().unwrap().contains(&id.to_string()));
    let (request, mut result) = job(&wait, "news.wait", json!({}));
    run(&mut app, request, None);
    publish_reply(&mut app, channels[1]);
    app.agents.book.grants[0].1 = Level::Ask;
    poll(&mut app, &mut rune::Tx::default());
    assert_eq!(result.try_recv().unwrap(), Err(missing()));
}

/// An active stream must check each event and stop as soon as its original access ends.
#[test]
fn live_subscription_access() {
    use actions::news::{Subscription, WaitForNews};
    for change in ["block", "level", "workspace", "owners", "channel", "stop", "disconnect"] {
        let (mut app, wait) = enabled();
        let workspace = app.home.as_ref().unwrap().store.workspace().id;
        let channels: Vec<_> = app.home.as_ref().unwrap().store.channels().take(2).map(|c| c.channel.id).collect();
        let (changes, mut updates) = mpsc::channel(4);
        let (mut request, mut result) = job(&wait, "news.wait", json!({}));
        request.subscription = Some(Subscription {
            filters: vec![
                WaitForNews { mentions: true, ..Default::default() },
                WaitForNews { channel: Some(channels[1]), replies: true, ..Default::default() },
            ],
            changes,
        });
        run(&mut app, request, None);
        assert!(app.agents.question.is_some());
        answer(&mut app, true);
        assert!(result.try_recv().unwrap().is_ok());
        app.agents.book.channels.insert(channels[0]);
        publish_reply(&mut app, channels[0]);
        assert!(matches!(updates.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        publish_reply(&mut app, channels[1]);
        assert_eq!(updates.try_recv(), Ok(0));
        assert_eq!(updates.try_recv(), Ok(1));
        match change {
            "block" => app.agents.book.grants[0].1 = Level::Blocked,
            "level" => app.agents.book.grants[0].1 = Level::Ask,
            "workspace" => {
                app.agents.book.workspaces.insert(workspace);
            }
            "owners" => owners_choose(&mut app, false),
            "channel" => {
                app.agents.book.channels.insert(channels[1]);
            }
            "stop" => actions::run(&mut app, actions::preferences::SetMcp { enabled: false }, |_| {}),
            _ => drop(wait),
        }
        publish_reply(&mut app, channels[1]);
        assert_eq!(updates.try_recv(), Err(mpsc::error::TryRecvError::Disconnected), "{change}");
    }
}

/// Local agent settings actions are hidden from tools/list and refused by both protocol and window.
#[tokio::test]
async fn agent_settings_actions_refused_by_mcp() {
    let (mut app, wait) = enabled();
    let workspace = app.home.as_ref().unwrap().store.workspace().id;
    let channel = app.home.as_ref().unwrap().channel().unwrap().id;
    let agent = peer(&wait).agent;
    app.agents.book.grants.push((agent.clone(), Level::Act));
    let folder = std::path::PathBuf::from("/tmp/rivet-agent-downloads");
    app.agents.book.download_folder = Some(folder.clone());

    let cases = [
        ("agents.set_permission", json!({"agent":agent,"level":"Blocked"})),
        ("agents.clear_download_folder", json!({})),
        ("agents.set_workspace_hidden", json!({"workspace":workspace,"hidden":true})),
        ("agents.set_channel_hidden", json!({"channel":channel,"hidden":true})),
    ];

    // Protocol layer: none appear in tools/list and every tools/call is rejected with -32602.
    let meta = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}});
    let mut input = format!("{}\n", json!({"jsonrpc":"2.0","id":0,"method":"tools/list","params":{"_meta":meta}}));
    for (index, (name, arguments)) in cases.iter().enumerate() {
        let call = json!({"jsonrpc":"2.0","id":index + 1,"method":"tools/call","params":{"name":name,"arguments":arguments,"_meta":meta}});
        input.push_str(&format!("{call}\n"));
    }
    let mut output = Vec::new();
    protocol::serve(input.as_bytes(), &mut output, None).await.unwrap();
    let frames: Vec<Value> =
        output.split(|b| *b == b'\n').filter(|line| !line.is_empty()).map(|line| serde_json::from_slice(line).unwrap()).collect();
    let tools = frames[0]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().all(|tool| !tool["name"].as_str().unwrap_or_default().starts_with("agents.")));
    for (index, (name, _)) in cases.iter().enumerate() {
        assert_eq!(frames[index + 1]["error"]["code"], -32602, "{name}");
    }

    // Window layer: forged jobs fail even at Level::Act and leave app.agents.book untouched.
    for (name, arguments) in cases {
        let spec = actions::find(name).unwrap();
        assert_eq!(spec.effect, Effect::Local);
        assert!(!allowed(spec));
        let (request, mut rx) = job(&wait, name, arguments);
        run(&mut app, request, None);
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed), "{name}");
    }
    assert_eq!(app.agents.book.grants[0].1, Level::Act);
    assert_eq!(app.agents.book.download_folder.as_ref(), Some(&folder));
    assert!(!app.agents.book.workspaces.contains(&workspace));
    assert!(!app.agents.book.channels.contains(&channel));

    // Local invocation revokes in-flight MCP work just like editing in Preferences > Agents.
    let (pending, mut rx) = job(&wait, "files.list", json!({}));
    run(&mut app, pending, None);
    assert_eq!(app.mcp.as_ref().unwrap().pending.len(), 1);
    actions::run(&mut app, actions::agents::SetChannelHidden { channel, hidden: true }, |_| {});
    assert!(app.mcp.as_ref().unwrap().pending.is_empty());
    assert!(rx.try_recv().is_err());
    assert!(app.agents.book.channels.contains(&channel));
}

/// Agent settings actions update grants by identity, clear downloads and toggle exclusions.
#[test]
fn agent_settings_actions_update_book_by_identity() {
    let mut app = demo::app(Backend::null());
    let workspace = app.home.as_ref().unwrap().store.workspace().id;
    let channel = app.home.as_ref().unwrap().channel().unwrap().id;

    let first = Agent { name: "Desk assistant".into(), program: "/usr/local/bin/desk-assistant".into() };
    let second = Agent { name: "Code helper".into(), program: "/usr/local/bin/code-helper".into() };
    let impostor = Agent { name: second.name.clone(), program: "/tmp/code-helper".into() };
    app.agents.book.grants.push((second.clone(), Level::Read));
    // Prepend another grant so `second` moves from index 0 to index 1.
    app.agents.book.grants.insert(0, (first.clone(), Level::Read));

    let (tx, mut rx) = oneshot::channel();
    actions::run(&mut app, actions::agents::SetPermission { agent: impostor, level: Level::Act }, move |r| {
        let _ = tx.send(r);
    });
    assert_eq!(rx.try_recv().unwrap().unwrap_err().code, actions::ActionErrorCode::NotFound);

    let (tx, mut rx) = oneshot::channel();
    actions::run(&mut app, actions::agents::SetPermission { agent: second.clone(), level: Level::Ask }, move |r| {
        let _ = tx.send(r);
    });
    assert!(rx.try_recv().unwrap().is_ok());
    assert_eq!(app.agents.book.grants[0], (first, Level::Read));
    assert_eq!(app.agents.book.grants[1], (second, Level::Ask));

    app.agents.book.download_folder = Some(std::path::PathBuf::from("/tmp/rivet-downloads"));
    actions::run(&mut app, actions::agents::ClearDownloadFolder {}, |_| {});
    assert!(app.agents.book.download_folder.is_none());

    actions::run(&mut app, actions::agents::SetWorkspaceHidden { workspace, hidden: true }, |_| {});
    assert!(app.agents.book.workspaces.contains(&workspace));
    actions::run(&mut app, actions::agents::SetWorkspaceHidden { workspace, hidden: false }, |_| {});
    assert!(!app.agents.book.workspaces.contains(&workspace));

    actions::run(&mut app, actions::agents::SetChannelHidden { channel, hidden: true }, |_| {});
    assert!(app.agents.book.channels.contains(&channel));
    actions::run(&mut app, actions::agents::SetChannelHidden { channel, hidden: false }, |_| {});
    assert!(!app.agents.book.channels.contains(&channel));
}
