//! Changes by agents: the question, the key of a repeated call, and what stays with the person.
use super::tests::{enabled, job, peer};
use super::*;
use crate::actions::ActionErrorCode;
use crate::app::Place;
use rivet_core::{ChannelId, Empty, MessageId, samples};
use serde_json::json;

/// What an agent waits for.
type Answer = oneshot::Receiver<Result<Value, ActionError>>;

/// A window with one agent at `level`, and the conversation that is open in it.
fn window(level: Level) -> (App, Arc<Wait>, ChannelId) {
    let (mut app, wait) = enabled();
    app.backend.clear_pending();
    app.agents.book.grants.push((peer(&wait).agent, level));
    let channel = app.home.as_ref().unwrap().channel().unwrap().id;
    (app, wait, channel)
}

/// Starts one call, as the queue does.
fn call(app: &mut App, wait: &Arc<Wait>, name: &str, arguments: Value) -> Answer {
    let (job, answer) = job(wait, name, arguments);
    run(app, job, None);
    answer
}

/// Delivers the answer of the server for `method`, then the answer for the agent.
fn deliver(app: &mut App, method: &'static str, answer: impl Serialize) {
    app.backend.take_call(method).unwrap().deliver(app, Ok(json!(answer)));
    poll(app, &mut rune::Tx::default());
}

/// The error of a call that has ended.
fn error(answer: &mut Answer) -> ActionError {
    answer.try_recv().unwrap().unwrap_err()
}

/// Read only refuses with a reason, Ask first waits for the person, and Act sends at once.
#[test]
fn each_level_sends_as_it_should() {
    let text = uuid::Uuid::new_v4().to_string();
    for (level, asks) in [(Level::Read, false), (Level::Ask, true), (Level::Act, false)] {
        let (mut app, wait, channel) = window(level);
        let mut sent = call(&mut app, &wait, "messages.send", json!({"channel":channel,"text":text}));
        assert_eq!(app.agents.question.is_some(), asks);
        if level == Level::Read {
            assert_eq!(error(&mut sent).code, ActionErrorCode::NotAllowed);
            assert_eq!(app.backend.pending_count("messages.post"), 0);
            continue;
        }
        if asks {
            assert_eq!(app.backend.pending_count("messages.post"), 0);
            assert!(app.agents.question.as_ref().unwrap().detail.contains(&text));
            answer(&mut app, true);
        }
        let mut message = samples::message(&text);
        message.channel = channel;
        deliver(&mut app, "messages.post", &message);
        assert_eq!(sent.try_recv().unwrap().unwrap()["id"], json!(message.id));
        assert_eq!(app.agents.book.history[0].target.channel, Some(channel));
    }
}

/// A refusal says so, and a second question waits for the first one.
#[test]
fn refusals_explain_themselves() {
    let (mut app, wait, channel) = window(Level::Ask);
    let mut first = call(&mut app, &wait, "messages.send", json!({"channel":channel,"text":"a"}));
    let mut second = call(&mut app, &wait, "messages.send", json!({"channel":channel,"text":"b"}));
    assert_eq!(error(&mut second).code, ActionErrorCode::Asking);
    answer(&mut app, false);
    assert_eq!(error(&mut first).code, ActionErrorCode::NotAllowed);
    assert_eq!(app.backend.pending_count("messages.post"), 0);
}

/// The same key gives the first result without a second change. Other input with it is refused.
#[test]
fn a_repeated_key_changes_nothing() {
    let (mut app, wait, _) = window(Level::Act);
    let arguments = json!({"name":"release","idempotency_key":"one"});
    let mut first = call(&mut app, &wait, "sections.create", arguments.clone());
    let request = app.backend.take_call("sections.create").unwrap();
    assert!(request.request.get("idempotency_key").is_none());

    // While nobody knows the result, a repeat must not make the change again.
    let mut early = call(&mut app, &wait, "sections.create", arguments.clone());
    assert_eq!(error(&mut early).code, ActionErrorCode::Unsure);
    assert_eq!(app.backend.pending_count("sections.create"), 0);

    // A change that certainly failed can run again with its key.
    request.deliver(&mut app, Err::<Value, _>(rivet_core::ApiError::invalid("Use another name.")));
    poll(&mut app, &mut rune::Tx::default());
    assert_eq!(error(&mut first).message, "Use another name.");
    let _again = call(&mut app, &wait, "sections.create", arguments);
    assert_eq!(app.backend.pending_count("sections.create"), 1);

    let mut other = call(&mut app, &wait, "sections.create", json!({"name":"other","idempotency_key":"one"}));
    assert_eq!(error(&mut other).code, ActionErrorCode::InvalidInput);
    let mut blank = call(&mut app, &wait, "sections.create", json!({"name":"other","idempotency_key":""}));
    assert_eq!(error(&mut blank).code, ActionErrorCode::InvalidInput);
    assert_eq!(app.backend.pending_count("sections.create"), 1);
}

/// A repeated message returns the first one. Its key also reaches the server, for after a restart.
#[test]
fn a_message_goes_out_once() {
    let (mut app, wait, channel) = window(Level::Act);
    let arguments = json!({"channel":channel,"text":"a","idempotency_key":"one"});
    let mut first = call(&mut app, &wait, "messages.send", arguments.clone());
    let post = app.backend.take_call("messages.post").unwrap();
    let nonce = post.request["nonce"].clone();
    let mut message = samples::message("a");
    message.channel = channel;
    post.deliver(&mut app, Ok(json!(message)));
    poll(&mut app, &mut rune::Tx::default());
    let sent = first.try_recv().unwrap().unwrap();
    let mut second = call(&mut app, &wait, "messages.send", arguments.clone());
    assert_eq!(second.try_recv().unwrap().unwrap(), sent);
    assert_eq!(app.backend.pending_count("messages.post"), 0);

    // A hidden conversation stays hidden, also in a remembered result.
    app.agents.book.channels.insert(channel);
    assert_eq!(error(&mut call(&mut app, &wait, "messages.send", arguments.clone())), missing());

    let (mut restarted, wait, _) = window(Level::Act);
    let _repeat = call(&mut restarted, &wait, "messages.send", arguments);
    assert_eq!(restarted.backend.take_call("messages.post").unwrap().request["nonce"], nonce);
}

/// A repeat still finds its first result after that call renamed the channel that it names.
#[test]
fn a_rename_by_name_can_repeat() {
    let (mut app, wait, _) = window(Level::Act);
    let mut channel = app.home.as_ref().unwrap().channel().unwrap().clone();
    let arguments = json!({"channel":format!("#{}", channel.name),"name":"renamed","idempotency_key":"one"});
    let mut first = call(&mut app, &wait, "channels.update", arguments.clone());
    if app.agents.question.is_some() {
        answer(&mut app, true);
    }
    channel.name = "renamed".into();
    deliver(&mut app, "channels.update", &channel);
    let renamed = first.try_recv().unwrap().unwrap();
    let store = &mut app.home.as_mut().unwrap().store;
    store.apply(rivet_core::EventSeq(store.seq().0 + 1), rivet_core::event::Event::ChannelUpdated { channel });

    let mut second = call(&mut app, &wait, "channels.update", arguments.clone());
    assert_eq!(second.try_recv().unwrap().unwrap(), renamed);
    assert_eq!(app.backend.pending_count("channels.update"), 0);
    // Without the key, nothing has the old name.
    let mut fresh = arguments;
    fresh.as_object_mut().unwrap().remove("idempotency_key");
    assert_eq!(error(&mut call(&mut app, &wait, "channels.update", fresh)), missing());
}

/// The question shows the text, and the deletion succeeds although its target is then gone.
#[test]
fn deleting_a_message_shows_its_text() {
    let (mut app, wait, channel) = window(Level::Act);
    let mut message = samples::message(&uuid::Uuid::new_v4().to_string());
    message.channel = channel;
    message.id = MessageId::new();
    let arguments = json!({"message":message.id});
    // Nobody can judge an ID alone. The agent must read the message first.
    assert_eq!(error(&mut call(&mut app, &wait, "messages.delete", arguments.clone())), missing());
    assert!(app.agents.question.is_none());

    let mut history = call(&mut app, &wait, "messages.history", json!({"channel":channel}));
    let page = json!({"messages":[message],"more_before":false,"more_after":false,"seq":1});
    app.backend.take_call("messages.history").unwrap().deliver(&mut app, Ok(page));
    poll(&mut app, &mut rune::Tx::default());
    assert!(history.try_recv().unwrap().is_ok());

    let mut deleted = call(&mut app, &wait, "messages.delete", arguments);
    assert!(app.agents.question.as_ref().unwrap().detail.contains(&message.text));
    answer(&mut app, true);
    deliver(&mut app, "messages.delete", Empty {});
    assert!(deleted.try_recv().unwrap().is_ok());
}

/// A question names the people. An ID alone tells the person nothing, and two people can share a first
/// name.
#[test]
fn a_question_names_people() {
    let (mut app, wait, channel) = window(Level::Act);
    let store = &mut app.home.as_mut().unwrap().store;
    let mut member = store.members().find(|member| member.id != store.me().id).unwrap().clone();
    member.display_name = "Grace".into();
    member.full_name = "Grace Hopper".into();
    store.apply(rivet_core::EventSeq(store.seq().0 + 1), rivet_core::Event::MemberUpdated { member: member.clone() });
    let _invite = call(&mut app, &wait, "channels.invite", json!({"channel":channel,"members":[member.id]}));
    assert!(app.agents.question.as_ref().unwrap().detail.contains("Grace Hopper (Grace)"));
}

/// The cells of a list item are a map, and a person cell holds members.
#[test]
fn names_stand_for_ids_in_list_cells() {
    let (app, wait, _) = window(Level::Act);
    let member = app.home.as_ref().unwrap().store.me().clone();
    let cells = |person: String| json!({"values":{"a":{"kind":"person","value":[person]},"b":{"kind":"text","value":"@nobody"}}});
    for name in ["lists.create_item", "lists.update_item"] {
        let (job, _answer) = job(&wait, name, json!({}));
        let mut arguments = cells(format!("@{}", member.display_name));
        names::resolve(&app, protocol::input_schema(job.spec).unwrap(), &mut arguments).unwrap();
        assert_eq!(arguments, cells(member.id.to_string()), "{name}");
    }
}

/// A name stands for an ID at any depth. One that fits nothing, several items or a hidden channel doesn't.
#[test]
fn names_stand_for_ids() {
    let (mut app, wait, channel) = window(Level::Act);
    let home = app.home.as_ref().unwrap();
    let name = home.channel().unwrap().name.to_uppercase();
    let mut people = home.store.members().cloned();
    let (first, mut second) = (people.next().unwrap(), people.next().unwrap());
    drop(people);

    let _sent = call(&mut app, &wait, "messages.send", json!({"channel":format!("#{name}"),"text":"#nowhere"}));
    let post = app.backend.take_call("messages.post").unwrap();
    assert_eq!((&post.request["channel"], &post.request["text"]), (&json!(channel), &json!("#nowhere")));

    let people = json!({"channel":name,"members":[format!("@{}", first.display_name)]});
    let _invited = call(&mut app, &wait, "channels.invite", people.clone());
    assert!(app.agents.question.as_ref().unwrap().detail.contains(&first.id.to_string()));
    answer(&mut app, false);

    // The kind of a share target says what its name belongs to.
    let share = |kind| json!({"list":uuid::Uuid::new_v4(),"target":{"kind":kind,"id":name},"access":"view"});
    let _shared = call(&mut app, &wait, "lists.share", share("channel"));
    assert!(app.agents.question.as_ref().unwrap().detail.contains(&channel.to_string()));
    answer(&mut app, false);
    assert_eq!(error(&mut call(&mut app, &wait, "lists.share", share("member"))), missing());

    second.display_name.clone_from(&first.display_name);
    let store = &mut app.home.as_mut().unwrap().store;
    store.apply(rivet_core::EventSeq(store.seq().0 + 1), rivet_core::event::Event::MemberUpdated { member: second });
    assert_eq!(error(&mut call(&mut app, &wait, "channels.invite", people)).code, ActionErrorCode::SeveralMatches);
    assert!(app.agents.question.is_none());

    app.agents.book.channels.insert(channel);
    assert_eq!(error(&mut call(&mut app, &wait, "messages.send", json!({"channel":name,"text":"a"}))), missing());
    assert_eq!(error(&mut call(&mut app, &wait, "messages.history", json!({"channel":name}))), missing());
}

/// Agents read about names in the schemas, and no client can refuse a name for its format.
#[test]
fn schemas_offer_names() {
    let schema = protocol::input_schema(crate::actions::find("channels.invite").unwrap()).unwrap();
    for id in ["ChannelId", "MemberId"] {
        let definition = &schema["$defs"][id];
        assert!(definition["description"].as_str().unwrap().contains("name") && definition["format"].is_null(), "{id}");
    }
}

/// An agent can join a public channel that it found. The question names the channel.
#[test]
fn an_agent_joins_a_channel_that_it_found() {
    let (mut app, wait, _) = window(Level::Act);
    let mut entry = app.home.as_ref().unwrap().channel().unwrap().clone();
    (entry.id, entry.name) = (ChannelId::new(), "release-notes".into());
    let arguments = json!({"channel":entry.id});
    assert_eq!(error(&mut call(&mut app, &wait, "channels.join", arguments.clone())), missing());

    let mut found = call(&mut app, &wait, "channels.browse", json!({}));
    deliver(&mut app, "channels.browse", json!({"channels":[{"channel":entry,"joined":false}],"next":null}));
    assert!(found.try_recv().unwrap().is_ok());
    let _joined = call(&mut app, &wait, "channels.join", arguments.clone());
    assert!(app.agents.question.as_ref().unwrap().detail.contains("release-notes"));
    answer(&mut app, true);
    assert_eq!(app.backend.pending_count("channels.join"), 1);

    // What the person hides later stays out of reach, although the agent has read about it.
    app.agents.book.channels.insert(entry.id);
    assert_eq!(error(&mut call(&mut app, &wait, "channels.join", arguments)), missing());
}

/// A bookmark request names no conversation. The question still shows the conversation and the title.
#[test]
fn a_bookmark_belongs_to_its_conversation() {
    let (mut app, wait, channel) = window(Level::Act);
    let id = uuid::Uuid::new_v4();
    let arguments = json!({"bookmark":id});
    assert_eq!(error(&mut call(&mut app, &wait, "bookmarks.remove", arguments.clone())), missing());

    let mut listed = call(&mut app, &wait, "bookmarks.list", json!({"channel":channel}));
    let (me, now) = (app.home.as_ref().unwrap().store.me().id, app.now);
    let row = json!({"id":id,"channel":channel,"title":"Release plan","url":"https://example.com","emoji":null,"position":0,
        "created_by":me,"created_at":now,"updated_at":now});
    deliver(&mut app, "bookmarks.list", json!({"bookmarks":[row],"seq":1}));
    assert!(listed.try_recv().unwrap().is_ok());
    let _removed = call(&mut app, &wait, "bookmarks.remove", arguments.clone());
    let question = app.agents.question.as_ref().unwrap();
    assert_eq!(question.target.channel, Some(channel));
    assert!(question.detail.contains("Release plan"));
    answer(&mut app, false);

    app.agents.book.channels.insert(channel);
    assert_eq!(error(&mut call(&mut app, &wait, "bookmarks.remove", arguments)), missing());
}

/// The question about an invite shows who loses it. An unknown invite gets no question.
#[test]
fn revoking_an_invite_shows_the_address() {
    let (mut app, wait, _) = window(Level::Act);
    let id = uuid::Uuid::new_v4();
    let arguments = json!({"invite":id});
    assert_eq!(error(&mut call(&mut app, &wait, "invites.revoke", arguments.clone())), missing());

    let mut listed = call(&mut app, &wait, "invites.list", json!({}));
    let (me, now) = (app.home.as_ref().unwrap().store.me().id, app.now);
    let row = json!({"id":id,"created_by":me,"role":"member","email":"sam@example.com","uses":0,"expires_at":now,"created_at":now});
    deliver(&mut app, "invites.list", json!({"invites":[row],"next":null}));
    assert!(listed.try_recv().unwrap().is_ok());
    let _revoked = call(&mut app, &wait, "invites.revoke", arguments);
    assert!(app.agents.question.as_ref().unwrap().detail.contains("sam@example.com"));
}

/// No field, list or link in a change can name a hidden conversation.
#[test]
fn changes_cannot_name_a_hidden_channel() {
    let (mut app, wait, channel) = window(Level::Act);
    let hidden = app.home.as_ref().unwrap().store.channels().find(|entry| entry.channel.id != channel).unwrap().channel.id;
    app.agents.book.channels.insert(hidden);
    let workspace = app.home.as_ref().unwrap().store.workspace().id;
    let link = format!("rivet://workspaces/{workspace}/channels/{hidden}");
    for (name, arguments) in [
        ("messages.send", json!({"channel":hidden,"text":"a"})),
        ("messages.send", json!({"channel":channel,"text":link})),
        ("window.open_channel", json!({"channel":hidden})),
        ("window.open_message_link", json!({"channel":hidden,"message":MessageId::new()})),
        ("groups.create", json!({"name":"a","handle":"a","default_channels":[hidden]})),
        ("lists.share", json!({"list":uuid::Uuid::new_v4(),"target":{"channel":hidden}})),
    ] {
        assert_eq!(error(&mut call(&mut app, &wait, name, arguments)), missing(), "{name}");
        assert!(app.agents.question.is_none(), "{name}");
    }
}

/// What the person typed stays. An agent can replace only a draft that an agent wrote.
#[test]
fn a_draft_of_the_person_stays() {
    let (mut app, wait, channel) = window(Level::Act);
    let place = Place { channel, thread: None };
    let home = app.home.as_mut().unwrap();
    home.drafts.clear();
    home.draft(place).text = "mine".into();
    let arguments = json!({"channel":channel,"text":"from an agent"});
    assert_eq!(error(&mut call(&mut app, &wait, "drafts.set", arguments.clone())).code, ActionErrorCode::NotAllowed);
    assert_eq!(app.backend.pending_count("drafts.set"), 0);
    assert_eq!(app.home.as_mut().unwrap().draft(place).text, "mine");

    app.home.as_mut().unwrap().draft(place).text = "from an agent".into();
    app.agents.drafts.insert(place, vec!["from an agent".into()]);
    let _saved = call(&mut app, &wait, "drafts.set", json!({"channel":channel,"text":"a better one"}));
    assert_eq!(app.backend.pending_count("drafts.set"), 1);
}

/// A save that fails leaves the earlier draft to the agent, so that it can try again.
#[test]
fn a_failed_save_keeps_the_draft_of_the_agent() {
    let (mut app, wait, channel) = window(Level::Act);
    let place = Place { channel, thread: None };
    app.home.as_mut().unwrap().drafts.clear();
    app.home.as_mut().unwrap().draft(place).text = "first".into();
    app.agents.drafts.insert(place, vec!["first".into()]);
    let set = |text: &str| json!({"channel":channel,"text":text});

    let mut refused = call(&mut app, &wait, "drafts.set", set("second"));
    let request = app.backend.take_call("drafts.set").unwrap();
    request.deliver(&mut app, Err::<Value, _>(rivet_core::ApiError::invalid("Use a shorter text.")));
    poll(&mut app, &mut rune::Tx::default());
    assert_eq!(error(&mut refused).message, "Use a shorter text.");
    assert_eq!(app.agents.drafts[&place], ["first"]);

    // Nobody knows which text the server has now, so the agent can change either one.
    let _lost = call(&mut app, &wait, "drafts.set", set("third"));
    let lost = rivet_core::ApiError::new(rivet_core::ErrorCode::Unreachable, "The connection was lost.");
    app.backend.take_call("drafts.set").unwrap().deliver(&mut app, Err::<Value, _>(lost));
    poll(&mut app, &mut rune::Tx::default());
    assert_eq!(app.agents.drafts[&place], ["first", "third"]);
    let _again = call(&mut app, &wait, "drafts.set", set("fourth"));
    assert_eq!(app.backend.pending_count("drafts.set"), 1);
}

/// An agent can open a workspace from the chooser. An item of a closed workspace stays out of reach.
#[test]
fn an_agent_opens_a_workspace_from_the_chooser() {
    let (mut app, wait, channel) = window(Level::Ask);
    let entry = app.workspaces[0].workspace.clone();
    app.home = None;
    assert_eq!(error(&mut call(&mut app, &wait, "messages.send", json!({"channel":channel,"text":"a"}))), missing());
    let arguments = json!({"workspace":entry.id});
    let mut opened = call(&mut app, &wait, "workspaces.open", arguments.clone());
    assert!(app.agents.question.as_ref().unwrap().detail.contains(&entry.name));
    answer(&mut app, true);
    assert!(opened.try_recv().is_err(), "the call waits for the workspace");

    app.agents.book.workspaces.insert(entry.id);
    assert_eq!(error(&mut call(&mut app, &wait, "workspaces.open", arguments)), missing());
}

/// An upload always asks, with the path. A link to another file is refused after the question.
#[cfg(unix)]
#[test]
fn an_upload_shows_the_real_path() {
    let (mut app, wait, _) = window(Level::Act);
    let folder = tempfile::tempdir().unwrap();
    // The temporary folder of macOS is behind a link, so use its real path.
    let folder = folder.path().canonicalize().unwrap();
    let (file, link) = (folder.join("report.txt"), folder.join("link.txt"));
    std::fs::write(&file, "a").unwrap();
    std::os::unix::fs::symlink(&file, &link).unwrap();
    for (path, works) in [(&file, true), (&link, false)] {
        let mut sent = call(&mut app, &wait, "files.upload", json!({"path":path}));
        assert!(app.agents.question.as_ref().unwrap().detail.contains(&path.display().to_string()));
        answer(&mut app, true);
        let inspect = app.backend.take_background().unwrap();
        inspect(&mut app);
        poll(&mut app, &mut rune::Tx::default());
        assert_eq!(app.backend.take_upload().is_some(), works);
        assert_eq!(sent.try_recv().is_ok(), !works);
    }
}

/// An agent can change how the app looks, but not which provider reads the person's drafts.
#[test]
fn only_the_person_chooses_a_provider() {
    let (mut app, wait, _) = window(Level::Act);
    assert!(call(&mut app, &wait, "preferences.set", json!({"underline_links":true})).try_recv().unwrap().is_ok());
    assert!(app.preferences.underline_links);
    let before = app.preferences.refine_with;
    let mut refused = call(&mut app, &wait, "preferences.set", json!({"refine_with":"anthropic"}));
    assert_eq!(error(&mut refused).code, ActionErrorCode::NotAllowed);
    assert_eq!(app.preferences.refine_with, before);
}
