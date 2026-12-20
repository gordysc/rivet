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
    for (enabled, name) in [(false, "preferences.get"), (true, "preferences.set_mcp"), (true, "messages.send")] {
        app.preferences.mcp = enabled;
        let (reply, mut rx) = oneshot::channel();
        run(
            &mut app,
            Job {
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
            subscription: None,
            peer: peer(&wait),
            spec: actions::find("preferences.get").unwrap(),
            arguments: json!({}),
            reply,
            waiting: Arc::downgrade(&wait),
        };
        assert!(jobs.try_send(Request::Call(job)).is_ok());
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
    (Job { subscription: None, peer: peer(wait), spec: actions::find(name).unwrap(), arguments, reply, waiting: Arc::downgrade(wait) }, rx)
}

/// Create a real bounded queue without starting a listener.
pub(super) fn enabled() -> (App, Arc<Wait>) {
    let mut app = demo::app(Backend::null());
    let (control, _) = watch::channel(None);
    app.mcp = Some(Service { control, jobs: None, pending: vec![], rate: Default::default() });
    actions::run(&mut app, actions::preferences::SetMcp { enabled: true }, |_| {});
    (app, Arc::new(Wait { window: Default::default() }))
}

/// Every effect needs a decision at each level, even before write tools ship.
#[test]
fn levels() {
    use Decision::{Allow, Confirm, Refuse};
    for (level, read, write, sensitive) in [
        (Level::Blocked, Refuse, Refuse, Refuse),
        (Level::Read, Allow, Refuse, Confirm),
        (Level::Ask, Allow, Confirm, Confirm),
        (Level::Act, Allow, Allow, Confirm),
    ] {
        assert_eq!(level.decide(Effect::Read), read);
        for effect in [Effect::Send, Effect::Write] {
            assert_eq!(level.decide(effect), write);
        }
        for effect in [Effect::Destroy, Effect::Access] {
            assert_eq!(level.decide(effect), sensitive);
        }
        for effect in [Effect::Local, Effect::Window] {
            assert_eq!(level.decide(effect), Refuse);
        }
    }
    let spec = actions::find("messages.send").unwrap();
    assert_eq!(spec.effect_for(&json!({"files":[rivet_core::FileId::new()]})), Effect::Access);
}

/// Neither discovery nor a forged request can expose these controls.
#[test]
fn private_controls() {
    for name in [
        "preferences.set_mcp",
        "preferences.set",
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
        "window.open_preferences",
    ] {
        assert!(actions::find(name).is_none_or(|spec| !allowed(spec) && Level::Act.decide(spec.effect) == Decision::Refuse), "{name}");
    }
    for action in actions::ACTIONS {
        if action.name.starts_with("window.") && action.name != "window.location" {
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
    app.agents.book.grants.push((peer(&wait).agent, Level::Read));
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
