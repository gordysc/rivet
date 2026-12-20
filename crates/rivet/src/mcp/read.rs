//! The window checks current access before dispatch and again before handing data to the transport.

use super::{Job, missing};
use crate::actions::ActionError;
use crate::app::App;
use rivet_core::{ChannelId, ListId, MemberId, WorkspaceId};
use schemars::Schema;
use serde_json::{Value, json};

/// Common policy hook for calls, returned objects, resource subscriptions and each live update.
/// The server authorizes reads of public channels outside the sidebar. Local reads require membership.
pub(crate) fn visible(app: &App, workspace: Option<WorkspaceId>, channel: Option<ChannelId>) -> bool {
    if workspace.is_some_and(|w| app.agents.book.hides(w) || super::closed(app, w))
        || channel.is_some_and(|c| app.agents.book.channels.contains(&c))
    {
        return false;
    }
    if workspace.is_none() && channel.is_none() {
        return true;
    }
    let Some(home) = &app.home else {
        return channel.is_none() && app.account.is_some() && app.workspaces.iter().any(|w| Some(w.workspace.id) == workspace);
    };
    app.account.is_some()
        && (workspace == Some(home.store.workspace().id)
            || (channel.is_none() && app.workspaces.iter().any(|w| Some(w.workspace.id) == workspace)))
        && channel.is_none_or(|id| {
            !home.files.is_channel_lost(id)
                && (home.store.me().role != rivet_core::workspace::Role::Guest || home.store.channel(id).is_some())
        })
}

/// Filter these arrays before adding display names or destinations.
const ROWS: &[&str] = &[
    "workspaces",
    "members",
    "channels",
    "messages",
    "threads",
    "pins",
    "items",
    "hits",
    "drafts",
    "files",
    "shares",
    "expansions",
    "reminders",
    "statuses",
    "groups",
    "emoji",
    "apps",
    "tokens",
    "webhooks",
    "custom",
    "lists",
    "comments",
    "canvases",
    "versions",
];

/// Lists without a server cursor use the same offset and page size.
fn collection(name: &str) -> Option<&'static str> {
    Some(match name {
        "members.list" => "members",
        "workspaces.list" => "workspaces",
        "drafts.list" => "drafts",
        "pins.list" => "pins",
        "scheduled.list" => "messages",
        "reminders.list" => "reminders",
        "status.list_scheduled" => "statuses",
        "groups.list" => "groups",
        "emoji.list" => "emoji",
        "apps.list" => "apps",
        "apps.list_tokens" => "tokens",
        "apps.list_webhooks" => "webhooks",
        "sections.list" => "custom",
        _ => return None,
    })
}

/// Describes the extra arguments only on lists that lack native pagination.
pub(super) fn schemas(name: &str, input: &mut Schema, output: &mut Schema) {
    if name == "files.download"
        && let Some(properties) = input.get_mut("properties").and_then(Value::as_object_mut)
    {
        properties.remove("dest_dir");
    }
    if collection(name).is_some() {
        let fields = input.ensure_object().entry("properties").or_insert_with(|| json!({}));
        fields["offset"] =
            json!({"type":"integer","minimum":0,"description":"Use next_offset from the previous page with the same filters."});
        fields["limit"] = json!({"type":"integer","minimum":1,"maximum":25,"default":10});
        output.ensure_object()["properties"]["data"]["description"] =
            json!("Pass next_offset as offset for the next page. Stop when absent.");
    }
}

/// Local lists are already in stable display order with ID tie breakers.
#[derive(Default)]
pub(super) struct Page {
    /// Number of items already seen.
    offset: usize,
    /// Maximum number to return.
    limit: usize,
}

impl Page {
    /// Validates page bounds and caps server requests before dispatch.
    pub(super) fn prepare(job: &mut Job) -> Result<Self, ActionError> {
        let name = job.spec.name;
        let args = &mut job.arguments;
        let invalid = || ActionError::invalid("Check the page size and offset.");
        if collection(name).is_some() {
            let offset = args.get("offset").map_or(Some(0), Value::as_u64).ok_or_else(invalid)?;
            let limit = args.get("limit").map_or(Some(10), Value::as_u64).filter(|n| (1..=25).contains(n)).ok_or_else(invalid)?;
            return Ok(Self { offset: usize::try_from(offset).map_err(|_| invalid())?, limit: limit as usize });
        }
        if matches!(
            name,
            "messages.history"
                | "activity.list"
                | "messages.sent"
                | "threads.messages"
                | "threads.list"
                | "saved.list"
                | "search.files"
                | "search.messages"
                | "search.quick"
                | "lists.list"
                | "lists.list_items"
                | "lists.list_comments"
                | "canvases.list"
                | "canvases.list_versions"
                | "search.canvases"
        ) {
            let limit = if args["limit"].is_null() { 10 } else { args["limit"].as_u64().ok_or_else(invalid)?.clamp(1, 25) };
            args["limit"] = json!(limit);
        }
        Ok(Self::default())
    }

    /// Moves only this page into the result. Never trim a page that has a server cursor.
    fn apply(&self, name: &str, data: &mut Value) {
        if let Some(key) = collection(name)
            && let Some(items) = data.get_mut(key).and_then(Value::as_array_mut)
        {
            let more = items.len() > self.offset.saturating_add(self.limit);
            *items = std::mem::take(items).into_iter().skip(self.offset).take(self.limit).collect();
            if more {
                data["next_offset"] = json!(self.offset + self.limit);
            }
        }
    }

    /// Check the scope before applying the offset or adding links.
    pub(super) fn present(&self, app: &App, target: super::Target, name: &str, data: &mut Value) -> Result<(), ActionError> {
        if matches!(name, "messages.history" | "threads.messages" | "pins.list")
            && let Some(channel) = target.channel
            && ["messages", "pins"]
                .iter()
                .filter_map(|key| data[key].as_array())
                .flatten()
                .any(|row| channel_id(row) != Some(channel) || (row["message"].is_object() && channel_id(&row["message"]) != Some(channel)))
        {
            return Err(missing());
        }
        // A late reply can contain a conversation the person just lost. Filter whole rows,
        // including excerpts and attachments, before calculating any continuation.
        let mut changed = false;
        for &key in ROWS {
            let Some(rows) = data.get_mut(key).and_then(Value::as_array_mut) else { continue };
            let before = rows.len();
            rows.retain(|row| {
                let workspace = row["workspace"]["id"].as_str().and_then(|id| id.parse().ok()).or(target.workspace);
                let channel = channel_id(row).or_else(|| channel_id(&row["message"])).or_else(|| channel_id(&row["list"]));
                if key == "lists"
                    && let Some(id) = row["list"]["id"].as_str().and_then(|s| s.parse::<ListId>().ok())
                    && app.home.as_ref().is_some_and(|h| h.store.is_list_removed(id))
                {
                    return false;
                }
                if !visible(app, workspace, channel) {
                    return false;
                }
                let Some(id) = channel else { return true };
                // Public search hits can be outside the sidebar. Personal lists can outlive membership.
                let joined = app.home.as_ref().is_some_and(|h| h.store.channel(id).is_some());
                joined
                    || (name != "channels.list"
                        && key != "lists"
                        && (collection(name).is_none() || key == "pins")
                        && (!row["channel"].is_object() || row["channel"]["kind"] == "public"))
            });
            changed |= rows.len() != before;
        }
        if changed {
            if let Some(cursor) = data.get_mut("next") {
                *cursor = Value::Null;
            }
            if let Some(obj) = data.as_object_mut() {
                obj.remove("next_offset");
            }
            super::policy::Book::visible_counts(data);
            if name == "files.list" {
                super::policy::Book::shared_files(data);
            }
        }
        self.apply(name, data);
        present(app, target.workspace, name, data)?;
        Ok(())
    }
}

/// Both server records and request arguments can identify a conversation.
fn channel_id(row: &Value) -> Option<ChannelId> {
    row["channel"].as_str().or_else(|| row["channel"]["id"].as_str())?.parse().ok()
}

/// Canonical app destinations. Files use the sharing message and drafts use their conversation.
fn link(workspace: WorkspaceId, row: &Value) -> String {
    let base = format!("rivet://workspaces/{workspace}");
    if let Some(member) = row["member"]["id"].as_str().or_else(|| row["display_name"].is_string().then(|| row["id"].as_str()).flatten()) {
        return format!("{base}/members/{member}");
    }
    let Some(channel) = channel_id(row) else { return base };
    let base = format!("{base}/channels/{channel}");
    let thread = row["thread"].as_str().or_else(|| row["root"]["id"].as_str());
    if let Some(message) = row["message"].as_str().or_else(|| row["author"].is_string().then(|| row["id"].as_str()).flatten()) {
        let Ok(message) = message.parse() else { return base };
        return rivet_core::links::MessageLink {
            workspace,
            channel,
            message,
            thread: thread.and_then(|root| root.parse().ok()),
            seq: row.get("message_seq").unwrap_or(&row["seq"]).as_i64().filter(|s| *s > 0).map(rivet_core::EventSeq),
        }
        .to_url_string();
    }
    thread.map_or(base.clone(), |root| format!("{base}/threads/{root}"))
}

/// Adds names and per-pane links to `window.location` without mixing main and thread panes.
fn present_location(app: &App, workspace: Option<WorkspaceId>, data: &mut Value) -> Result<(), ActionError> {
    if !data.is_object() {
        return Ok(());
    }
    let workspace = data["workspace"].as_str().and_then(|id| id.parse().ok()).or(workspace);
    let channel = channel_id(data);
    let thread_channel = data["thread_channel"].as_str().and_then(|id| id.parse().ok());
    if !visible(app, workspace, channel) || !visible(app, workspace, thread_channel) {
        return Err(missing());
    }
    let Some(ws) = workspace else { return Ok(()) };
    if let Some(home) = &app.home {
        if let Some(id) = channel
            && let Some(entry) = home.store.channel(id)
        {
            data["channel_name"] = json!(home.channel_title(&entry.channel));
        }
        if let Some(id) = thread_channel
            && let Some(entry) = home.store.channel(id)
        {
            data["thread_channel_name"] = json!(home.channel_title(&entry.channel));
        }
    }
    let selected = data["selected"].as_str().and_then(|id| id.parse().ok());
    let pane = match data["selected_pane"].as_str() {
        Some("main") => Some(crate::actions::news::SelectionPane::Main),
        Some("thread") => Some(crate::actions::news::SelectionPane::Thread),
        _ => None,
    };
    let channel_link = channel.map(|ch| {
        if pane == Some(crate::actions::news::SelectionPane::Main)
            && let Some(message) = selected
        {
            rivet_core::links::MessageLink { workspace: ws, channel: ch, message, thread: None, seq: None }.to_url_string()
        } else {
            format!("rivet://workspaces/{ws}/channels/{ch}")
        }
    });
    let thread_root = data["thread"].as_str().and_then(|id| id.parse().ok());
    let thread_link = thread_channel.zip(thread_root).map(|(ch, root)| {
        if pane == Some(crate::actions::news::SelectionPane::Thread)
            && let Some(message) = selected
        {
            rivet_core::links::MessageLink { workspace: ws, channel: ch, message, thread: Some(root), seq: None }.to_url_string()
        } else {
            format!("rivet://workspaces/{ws}/channels/{ch}/threads/{root}")
        }
    });
    let id = match pane {
        Some(crate::actions::news::SelectionPane::Main) => data["selected"].as_str().or_else(|| data["channel"].as_str()),
        Some(crate::actions::news::SelectionPane::Thread) => data["selected"].as_str().or_else(|| data["thread"].as_str()),
        None => data["thread"].as_str().or_else(|| data["channel"].as_str()),
    }
    .or_else(|| data["workspace"].as_str())
    .map(str::to_owned);
    if let Some(url) = &channel_link {
        data["channel_link"] = json!(url);
    }
    if let Some(url) = &thread_link {
        data["thread_link"] = json!(url);
    }
    let primary = match pane {
        Some(crate::actions::news::SelectionPane::Thread) => thread_link.or(channel_link),
        Some(crate::actions::news::SelectionPane::Main) => channel_link.or(thread_link),
        None => thread_link.or(channel_link),
    };
    data["link"] = json!(primary.unwrap_or_else(|| format!("rivet://workspaces/{ws}")));
    if let Some(id) = id {
        data["id"] = json!(id);
    }
    Ok(())
}

/// Adds human names and destinations to each object while retaining the typed action fields.
fn present(app: &App, workspace: Option<WorkspaceId>, name: &str, data: &mut Value) -> Result<(), ActionError> {
    if name == "window.location" {
        return present_location(app, workspace, data);
    }
    if matches!(name, "channels.members" | "groups.members")
        && let Some(ws) = workspace
        && let Some(home) = &app.home
        && let Some(ids) = data["members"].as_array()
    {
        let people = ids
            .iter()
            .filter_map(|id| {
                let member = home.store.member(id.as_str()?.parse().ok()?)?;
                let mut row = json!({"id":member.id,"display_name":member.display_name});
                row["link"] = json!(link(ws, &row));
                Some(row)
            })
            .collect::<Vec<_>>();
        data["people"] = json!(people);
    }
    if name == "files.list" {
        let shares = data["shares"].as_array().cloned().unwrap_or_default();
        if let Some(files) = data["files"].as_array_mut() {
            for file in files {
                if let Some(share) = shares.iter().find(|s| s["file"] == file["id"])
                    && let Some(ws) = workspace
                {
                    file["link"] = json!(link(ws, share));
                }
            }
        }
    }
    for &key in ROWS {
        if let Some(items) = data.get_mut(key).and_then(Value::as_array_mut) {
            for row in items.iter_mut() {
                describe(app, workspace, row)?;
            }
        }
    }
    for key in ["post", "thread", "me"] {
        if data[key].is_object() {
            describe(app, workspace, &mut data[key])?;
        }
    }
    if data["channel"].is_string() || data["member"].is_object() || data["workspace"].is_object() {
        describe(app, workspace, data)?;
    }
    Ok(())
}

/// Handles nested messages and thread previews using their own author and channel.
fn describe(app: &App, workspace: Option<WorkspaceId>, row: &mut Value) -> Result<(), ActionError> {
    if !row.is_object() {
        return Ok(());
    }
    let workspace = row["workspace"]["id"].as_str().and_then(|id| id.parse().ok()).or(workspace);
    let channel = channel_id(row);
    if !visible(app, workspace, channel) {
        return Err(missing());
    }
    let Some(ws) = workspace else { return Ok(()) };
    if let Some(home) = &app.home {
        if let Some(id) = channel {
            if let Some(entry) = home.store.channel(id) {
                row["channel_name"] = json!(home.channel_title(&entry.channel));
            } else if row["channel"].is_object() && row["channel"]["kind"] != "public" {
                return Err(missing());
            } else if let Some(title) = row["channel"]["name"].as_str() {
                row["channel_name"] = json!(title);
            }
        }
        for key in ["author", "actor", "uploaded_by", "pinned_by"] {
            if let Some(id) = row[key].as_str().and_then(|s| s.parse::<MemberId>().ok()) {
                row[format!("{key}_name")] = json!(home.member_name(id));
            }
        }
        if let Some(ids) = row.get_mut("channels").and_then(Value::as_array_mut) {
            ids.retain(|id| {
                id.as_str()
                    .and_then(|s| s.parse().ok())
                    .is_some_and(|id| home.store.channel(id).is_some() && visible(app, workspace, Some(id)))
            });
        }
    }
    // A forward can name a private source. Do not reveal its metadata or any cached expansion.
    if let Some(source) = channel_id(&row["forwarded"])
        && (!visible(app, workspace, Some(source)) || !app.home.as_ref().is_some_and(|h| h.store.channel(source).is_some()))
        && let Some(object) = row.as_object_mut()
    {
        object.remove("forwarded");
    }
    for key in ["message", "root", "file"] {
        if row[key].is_object() {
            describe(app, workspace, &mut row[key])?;
        }
    }
    if let Some(replies) = row.get_mut("replies").and_then(Value::as_array_mut) {
        for reply in replies {
            describe(app, workspace, reply)?;
        }
    }
    if row["link"].is_null() {
        row["link"] = if row["message"].is_object() { row["message"]["link"].clone() } else { json!(link(ws, row)) };
    }
    let destination = row["link"].clone();
    if let Some(files) = row.get_mut("files").and_then(Value::as_array_mut) {
        for file in files.iter_mut().filter(|f| f.is_object()) {
            file["link"] = destination.clone();
            describe(app, workspace, file)?;
        }
    }
    if row["file"].is_object() {
        row["file"]["link"] = row["link"].clone();
    }
    if row["id"].is_null() {
        for pointer in
            ["/root/id", "/file/id", "/message/id", "/message", "/member/id", "/channel/id", "/thread", "/channel", "/workspace/id"]
        {
            if let Some(id) = row.pointer(pointer).filter(|v| v.is_string()) {
                row["id"] = id.clone();
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Exercise replies on the same queue boundary as the desktop.
    use super::*;
    use crate::mcp::{
        self, poll, run,
        tests::{enabled, job, peer},
    };
    use rivet_client::gateway::Update;
    use rivet_core::{Event, EventSeq, MessageId, event::Mentions, message::HistoryOutput, samples};
    use std::sync::Arc;
    use tokio::sync::oneshot;

    /// A signed-in window with no network, real clock or running listener.
    fn window() -> (App, Arc<mcp::Wait>) {
        let (mut app, wait) = enabled();
        app.backend.clear_pending();
        app.agents.book.grants.push((peer(&wait).agent, mcp::Level::Read));
        (app, wait)
    }

    /// Keep the receiver so tests can simulate cancellation.
    fn request(app: &mut App, wait: &Arc<mcp::Wait>, name: &str, arguments: Value) -> oneshot::Receiver<Result<Value, ActionError>> {
        let (job, answer) = job(wait, name, arguments);
        run(app, job, None);
        answer
    }

    /// Generates only IDs and positions. Message bodies never enter fixtures.
    fn post(app: &mut App, thread: Option<MessageId>) -> MessageId {
        let home = app.home.as_ref().unwrap();
        let mut message = samples::message("");
        message.channel = home.channel().unwrap().id;
        message.author = home.store.members().find(|m| m.id != home.store.me().id).unwrap().id;
        message.id = MessageId::new();
        message.thread = thread;
        message.seq = EventSeq(home.store.seq().0 + 1);
        let id = message.id;
        let mentions = Mentions { members: vec![home.store.me().id], ..Default::default() };
        app.apply(Update::Event { seq: message.seq, event: Event::MessagePosted { message, mentions, nonce: None } });
        id
    }

    /// A history request must not refresh the current transcript or mark it read.
    #[test]
    fn background_reads_leave_the_view_alone() {
        let (mut app, wait) = window();
        let selected = post(&mut app, None);
        let home = app.home.as_mut().unwrap();
        let place = home.transcript.place().unwrap();
        home.transcript.select(Some(selected));
        home.transcript.set_list_focused(true);
        let marker = uuid::Uuid::new_v4().to_string();
        home.draft(place).text = marker.clone();
        let unread = home.store.unread(place.channel);
        assert!(unread.has_unread);
        let version = home.store.timeline(place.channel).unwrap().version();
        let range = home.transcript.visible_item_range();
        let seq = home.store.seq();
        let mut history = request(&mut app, &wait, "messages.history", json!({"channel":place.channel}));
        app.backend
            .take_call("messages.history")
            .unwrap()
            .deliver(&mut app, Ok(HistoryOutput { seq, messages: vec![], more_before: false, more_after: false, expansions: vec![] }));
        let mut drafts = request(&mut app, &wait, "drafts.list", json!({}));
        app.backend.take_call("drafts.list").unwrap().deliver(&mut app, Ok(rivet_core::drafts::ListOutput { seq, drafts: vec![] }));
        poll(&mut app, &mut rune::Tx::default());
        assert!(history.try_recv().unwrap().is_ok() && drafts.try_recv().unwrap().is_ok());
        let location = request(&mut app, &wait, "window.location", json!({})).try_recv().unwrap().unwrap();
        assert_eq!(location["selected"], json!(selected));
        assert_eq!(location["selected_pane"], json!("main"));
        let home = app.home.as_ref().unwrap();
        assert_eq!(home.transcript.place(), Some(place));
        assert_eq!(home.transcript.visible_item_range(), range);
        assert!(home.transcript.is_list_focused() && home.drafts[&place].text == marker);
        assert_eq!(home.store.unread(place.channel), unread);
        assert_eq!(home.store.timeline(place.channel).unwrap().version(), version);
        assert_eq!(app.backend.pending_count("channels.markRead"), 0);
    }

    /// A stale personal list can contain a draft for a conversation outside the sidebar.
    #[test]
    fn skips_inaccessible_drafts_before_paging() {
        use rivet_core::drafts::{Draft, ListOutput};
        let (mut app, wait) = window();
        let home = app.home.as_ref().unwrap();
        let joined = home.channel().unwrap().id;
        let seq = home.store.seq();
        let hidden = home.store.channels().find(|c| c.channel.id != joined).unwrap().channel.id;
        app.agents.book.channels.insert(hidden);
        let drafts = [ChannelId::new(), hidden, joined]
            .into_iter()
            .map(|channel| Draft { channel, thread: None, version: seq, text: String::new(), updated_at: app.now })
            .collect();
        let mut result = request(&mut app, &wait, "drafts.list", json!({"limit":1}));
        app.backend.take_call("drafts.list").unwrap().deliver(&mut app, Ok(ListOutput { seq, drafts }));
        poll(&mut app, &mut rune::Tx::default());
        let page = result.try_recv().unwrap().unwrap();
        assert_eq!(page["drafts"][0]["id"], json!(joined));
        assert!(!page.to_string().contains(&hidden.to_string()));
        assert!(page.get("next_offset").is_none());
    }

    /// A late server page cannot restore access after the gateway removes a channel.
    #[test]
    fn revoked_channel_and_other_workspace_are_invisible() {
        let (mut app, wait) = window();
        let home = app.home.as_ref().unwrap();
        let channel = home.channel().unwrap().id;
        let seq = EventSeq(home.store.seq().0 + 1);
        let mut history = request(&mut app, &wait, "messages.history", json!({"channel":channel}));
        let call = app.backend.take_call("messages.history").unwrap();
        let mut message = samples::message("");
        message.channel = channel;
        app.apply(Update::Event { seq, event: Event::ChannelDeleted { channel } });
        call.deliver(
            &mut app,
            Ok(HistoryOutput { seq, messages: vec![message], more_before: false, more_after: false, expansions: vec![] }),
        );
        poll(&mut app, &mut rune::Tx::default());
        assert!(history.try_recv().unwrap().is_err());
        for args in [json!({"channel":channel}), json!({"workspace":WorkspaceId::new()}), json!({"channel":ChannelId::new()})] {
            assert!(request(&mut app, &wait, "news.wait", args).try_recv().unwrap().is_err());
        }
    }

    /// Concatenating all pages returns every person exactly once, including display name ties.
    #[test]
    fn pages_cover_the_directory() {
        let (mut app, wait) = window();
        let mut expected: Vec<_> = app.home.as_ref().unwrap().store.members().map(|m| m.id).collect();
        let mut actual = Vec::new();
        let mut offset = 0;
        loop {
            let page = request(&mut app, &wait, "members.list", json!({"include_deactivated":true,"limit":2,"offset":offset}))
                .try_recv()
                .unwrap()
                .unwrap();
            for row in page["members"].as_array().unwrap() {
                let id: MemberId = row["id"].as_str().unwrap().parse().unwrap();
                assert!(row["link"].as_str().unwrap().ends_with(&format!("/members/{id}")));
                actual.push(id);
            }
            let Some(next) = page["next_offset"].as_u64() else { break };
            assert!(next > offset && next <= expected.len() as u64);
            offset = next;
        }
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    /// A nonmatching post cannot end a thread wait. The mock timer advances without sleeping.
    #[test]
    fn arrival_timeout_disconnect_and_close() {
        let (mut app, wait) = window();
        let channel = app.home.as_ref().unwrap().channel().unwrap().id;
        let root = MessageId::new();
        let mut reply = request(&mut app, &wait, "news.wait", json!({"channel":channel,"thread":root,"mentions":true}));
        let deadline = app.backend.take_delayed().unwrap();
        post(&mut app, None);
        poll(&mut app, &mut rune::Tx::default());
        assert!(matches!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        let id = post(&mut app, Some(root));
        poll(&mut app, &mut rune::Tx::default());
        assert_eq!(reply.try_recv().unwrap().unwrap()["post"]["message"], json!(id));
        deadline.run(&mut app);
        app.backend.clear_pending();
        let mut timed = request(&mut app, &wait, "news.wait", json!({"seconds":1}));
        app.backend.take_delayed().unwrap().run(&mut app);
        poll(&mut app, &mut rune::Tx::default());
        assert!(timed.try_recv().unwrap().unwrap()["post"].is_null());
        let mut disconnected = request(&mut app, &wait, "news.wait", json!({}));
        drop(wait);
        poll(&mut app, &mut rune::Tx::default());
        assert!(disconnected.try_recv().is_err());
        let wait = Arc::new(mcp::Wait { window: Default::default() });
        let mut closed = request(&mut app, &wait, "news.wait", json!({}));
        app.leave_workspace();
        poll(&mut app, &mut rune::Tx::default());
        assert!(closed.try_recv().unwrap().is_err());
    }

    /// Main and thread panes keep separate channels, selection panes and links, and hidden threads disappear.
    #[test]
    fn window_location_separates_main_and_thread_panes() {
        let (mut app, wait) = window();
        let ws = app.home.as_ref().unwrap().store.workspace().id;
        let main_ch = app.home.as_ref().unwrap().channel().unwrap().id;
        let thread_ch = app.home.as_ref().unwrap().store.channels().find(|c| c.channel.id != main_ch).unwrap().channel.id;
        let main_msg = MessageId::new();
        let root = MessageId::new();
        let reply = MessageId::new();

        // Thread open in a different channel than the main pane, with selection in the thread pane.
        let mut thread_pane = crate::pages::transcript::Transcript::new(crate::app::Place { channel: thread_ch, thread: Some(root) }, None);
        thread_pane.select(Some(reply));
        let home = app.home.as_mut().unwrap();
        home.transcript.select(Some(main_msg));
        home.thread = Some(thread_pane);

        let location = request(&mut app, &wait, "window.location", json!({})).try_recv().unwrap().unwrap();
        let expected_thread_msg =
            rivet_core::links::MessageLink { workspace: ws, channel: thread_ch, message: reply, thread: Some(root), seq: None }
                .to_url_string();
        let expected_main_ch = format!("rivet://workspaces/{ws}/channels/{main_ch}");
        assert_eq!(location["channel"], json!(main_ch));
        assert_eq!(location["thread_channel"], json!(thread_ch));
        assert!(location["thread_channel_name"].is_string());
        assert_eq!(location["thread"], json!(root));
        assert_eq!(location["selected"], json!(reply));
        assert_eq!(location["selected_pane"], json!("thread"));
        assert_eq!(location["link"], json!(expected_thread_msg));
        assert_eq!(location["thread_link"], json!(expected_thread_msg));
        assert_eq!(location["channel_link"], json!(expected_main_ch));
        assert_eq!(app.agents.book.history[0].target.channel, Some(thread_ch));
        assert_eq!(app.agents.book.history[0].target.message, Some(reply));
        assert_eq!(app.agents.book.history[0].target.thread, Some(root));

        // Selection in the main pane while the other channel's thread stays open: main link has no thread.
        app.home.as_mut().unwrap().thread.as_mut().unwrap().select(None);
        let location = request(&mut app, &wait, "window.location", json!({})).try_recv().unwrap().unwrap();
        let expected_main_msg =
            rivet_core::links::MessageLink { workspace: ws, channel: main_ch, message: main_msg, thread: None, seq: None }.to_url_string();
        let expected_thread_root = format!("rivet://workspaces/{ws}/channels/{thread_ch}/threads/{root}");
        assert_eq!(location["selected"], json!(main_msg));
        assert_eq!(location["selected_pane"], json!("main"));
        assert_eq!(location["link"], json!(expected_main_msg));
        assert_eq!(location["channel_link"], json!(expected_main_msg));
        assert_eq!(location["thread_link"], json!(expected_thread_root));
        assert_eq!(app.agents.book.history[0].target.channel, Some(main_ch));
        assert_eq!(app.agents.book.history[0].target.message, Some(main_msg));
        assert_eq!(app.agents.book.history[0].target.thread, None);

        // No selection in either pane: thread link uses thread_channel, not main channel.
        app.home.as_mut().unwrap().transcript.select(None);
        let location = request(&mut app, &wait, "window.location", json!({})).try_recv().unwrap().unwrap();
        assert!(location["selected"].is_null());
        assert!(location["selected_pane"].is_null());
        assert_eq!(location["link"], json!(expected_thread_root));
        assert_eq!(location["channel_link"], json!(expected_main_ch));
        assert_eq!(location["thread_link"], json!(expected_thread_root));

        // Hide the thread's conversation: nothing about the thread or its selection appears.
        let home = app.home.as_mut().unwrap();
        home.transcript.select(Some(main_msg));
        home.thread.as_mut().unwrap().select(Some(reply));
        app.agents.book.channels.insert(thread_ch);
        let location = request(&mut app, &wait, "window.location", json!({})).try_recv().unwrap().unwrap();
        assert_eq!(location["channel"], json!(main_ch));
        assert!(location["thread_channel"].is_null());
        assert!(location["thread"].is_null());
        assert_eq!(location["selected"], json!(main_msg));
        assert_eq!(location["selected_pane"], json!("main"));
        assert_eq!(location["link"], json!(expected_main_msg));
        assert!(location.get("thread_link").is_none());
        assert!(location.get("thread_channel_name").is_none());
        let text = location.to_string();
        assert!(!text.contains(&thread_ch.to_string()));
        assert!(!text.contains(&root.to_string()));
        assert!(!text.contains(&reply.to_string()));

        // The output schema advertises both new Position fields.
        let (_, output) = (crate::actions::find("window.location").unwrap().schemas)();
        let schema_text = json!(output).to_string();
        assert!(schema_text.contains("\"thread_channel\""));
        assert!(schema_text.contains("\"selected_pane\""));
    }
}
