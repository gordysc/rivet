//! Local decisions, the single effect check, and the view of Rivet that agents may see.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use rivet_core::{AccountId, BookmarkId, ChannelId, ErrorCode, ListId, MessageId, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{Job, Peer, Wait};
use crate::actions::{self, ActionError, ActionErrorCode, ActionSpec, Effect};
use crate::app::{App, Place};
use crate::saved::Saver;

/// A self-reported label paired with the executable that the OS identified.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Agent {
    /// A short plain label. Never use it alone for a grant.
    pub name: String,
    /// Full path prevents equal file names in different directories from sharing grants.
    pub program: String,
}

/// A label must fit in full. Reject invisible direction controls instead of merging distinct names.
pub(super) fn plain(value: &str, limit: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= limit && !value.chars().any(unsafe_char)
}

/// Whether a character shows as itself in a line of text.
pub(super) fn plain_char(c: char) -> bool {
    !unsafe_char(c)
}

/// These characters can move or disguise the surrounding trusted text.
fn unsafe_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// A remembered refusal or one of the three permission levels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum Level {
    /// Refuse even reads until the person changes this setting.
    Blocked,
    /// Initial grant.
    #[default]
    Read,
    /// Confirm each change.
    Ask,
    /// Confirm only destructive actions and changes of audience.
    Act,
}

/// What must happen before execution.
#[derive(PartialEq, Eq, Debug)]
pub(super) enum Decision {
    /// Do not run or ask.
    Refuse,
    /// Require a fresh decision on this exact call.
    Confirm,
    /// No further question.
    Allow,
}

impl Level {
    /// Evaluate the declared effect even for a forged queue entry.
    pub(super) fn decide(self, effect: Effect) -> Decision {
        use Decision::{Allow, Confirm, Refuse};
        match (self, effect) {
            (Self::Blocked, _) | (_, Effect::Local) => Refuse,
            (_, Effect::Read) => Allow,
            (Self::Read, _) => Refuse,
            (_, Effect::Destroy | Effect::Access) => Confirm,
            (Self::Ask, Effect::Window | Effect::Write | Effect::Send) => Confirm,
            (Self::Act, Effect::Window | Effect::Write | Effect::Send) => Allow,
        }
    }
}

/// A stable index into the grants identifies the agent without copying its label to the log.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Entry {
    /// Index in the append-only grant list.
    pub agent: usize,
    /// Registry constant, never a wire value.
    pub action: String,
    /// Local completion time, stored as a UTC instant.
    pub at: jiff::Timestamp,
    /// IDs only. Never keep a supplied URL or a query.
    pub target: Target,
}

/// Identifiers for navigation and for checking the open workspace again.
#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    /// Account that started the call.
    pub account: Option<AccountId>,
    /// Open workspace at the time of the call.
    pub workspace: Option<WorkspaceId>,
    /// A returned profile, if the agent inspected one member.
    #[serde(default)]
    pub member: Option<rivet_core::MemberId>,
    /// Conversation, when the operation has one.
    pub channel: Option<ChannelId>,
    /// Returned message or link target.
    pub message: Option<MessageId>,
    /// Root of a reply.
    pub thread: Option<MessageId>,
    /// Position to load for a message outside the local timeline.
    pub seq: Option<rivet_core::EventSeq>,
}

/// Decode only typed identifiers into a navigation target.
fn field<T: serde::de::DeserializeOwned>(value: &Value, key: &str) -> Option<T> {
    serde_json::from_value(value.get(key)?.clone()).ok()
}

impl Target {
    /// Bind even a delayed question to its original account and workspace.
    pub(crate) fn current(app: &App) -> Self {
        Self {
            account: app.account.as_ref().map(|a| a.id),
            workspace: app.home.as_ref().map(|h| h.store.workspace().id),
            ..Self::default()
        }
    }

    /// Whether this fresh target is the one that a call started with.
    ///
    /// Another answer can name the channel of a document while the call runs. The channel is then
    /// new here, but the destination is the same. [`Book::target`] has checked that channel.
    pub(super) fn continues(self, start: Self) -> bool {
        self == start || (start.channel.is_none() && Self { channel: None, ..self } == start)
    }

    /// Prefer the actual result, including the first matching message in a page.
    pub(super) fn result(mut self, data: &Value) -> Self {
        self.member = field(&data["member"], "id");
        // `window.location` carries main and thread panes separately; keep Target on one pane.
        if data.get("thread_channel").is_some() {
            match data["selected_pane"].as_str() {
                Some("thread") => {
                    self.channel = field(data, "thread_channel");
                    self.message = field(data, "selected");
                    self.thread = field(data, "thread");
                }
                Some("main") => {
                    self.channel = field(data, "channel");
                    self.message = field(data, "selected");
                    self.thread = None;
                }
                _ if field::<ChannelId>(data, "thread_channel").is_some() => {
                    self.channel = field(data, "thread_channel");
                    self.message = None;
                    self.thread = field(data, "thread");
                }
                _ => {
                    self.channel = field(data, "channel");
                    self.message = None;
                    self.thread = None;
                }
            }
            return self;
        }
        let row = [
            &data["messages"][0],
            &data["hits"][0]["message"],
            &data["hits"][0],
            &data["threads"][0]["root"],
            &data["thread"]["root"],
            &data["items"][0]["message"],
            &data["items"][0],
            &data["post"],
            &data["pins"][0]["message"],
            &data["shares"][0],
            &data["list"],
            data,
        ]
        .into_iter()
        .find(|row| row["channel"].is_string() || row["channel"]["id"].is_string());
        if let Some(row) = row {
            self.channel = field(row, "channel").or_else(|| field(&row["channel"], "id"));
            self.message = field(row, "message").or_else(|| row.get("author").and_then(|_| field(row, "id")));
            self.thread = field(row, "thread");
            self.seq = field(row, "message_seq").or_else(|| field(row, "seq"));
        }
        self
    }
}

/// Arguments that name a document with contents of its own.
const DOCUMENTS: [&str; 2] = ["list", "canvas"];
/// Arguments that name one item of the open workspace.
const ITEMS: [&str; 12] =
    ["channel", "message", "file", "files", "group", "scheduled", "reminder", "list", "canvas", "bookmark", "member", "invite"];
/// Reads whose answer names the document's channel, so the answer itself can be checked.
const DOCUMENT_READS: [&str; 2] = ["lists.get", "canvases.get"];
/// Most documents to remember. After that, an agent must read a document again first.
const MAX_OWNERS: usize = 4096;
/// Most items whose names and messages to remember for the questions.
const MAX_SEEN: usize = 4096;

/// What an answer told an agent about one item, so that a question can describe it to the person.
#[derive(Clone)]
struct Seen {
    /// The conversation that a message or a bookmark is in. Empty for every other item.
    channel: Option<ChannelId>,
    /// Whether the label is the text of a message.
    message: bool,
    /// The whole text of a message, or the name of another item.
    label: String,
}

/// Local settings and the last 100 successful actions. No tool serializes this type.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Book {
    /// Grants stay in insertion order so their indices remain stable.
    pub grants: Vec<(Agent, Level)>,
    /// Entire workspaces to omit from every response.
    pub workspaces: HashSet<WorkspaceId>,
    /// Conversation IDs are unique across workspaces.
    pub channels: HashSet<ChannelId>,
    /// Only the local folder picker can enable agent downloads.
    #[serde(default)]
    pub download_folder: Option<PathBuf>,
    /// Newest first.
    pub history: VecDeque<Entry>,
    /// The channel of each document that an agent was shown, or `None` for one outside a channel.
    /// Requests for the contents of a document name only the document.
    #[serde(skip)]
    owners: HashMap<Uuid, Option<ChannelId>>,
    /// The messages and named items in recent answers. This never goes to disk.
    #[serde(skip)]
    seen: HashMap<Uuid, Seen>,
    /// Files that an agent uploaded. No conversation holds them until a message shares them.
    #[serde(skip)]
    uploads: HashSet<rivet_core::FileId>,
    /// Workspaces whose owners turned agents off. [`follow_owners`] copies this from the server's data.
    #[serde(skip)]
    closed: HashSet<WorkspaceId>,
}

impl Book {
    /// Find the grant by both parts of the identity.
    pub(crate) fn grant(&self, agent: &Agent) -> Option<(usize, Level)> {
        self.grants.iter().enumerate().find(|(_, (a, _))| a == agent).map(|(i, (_, level))| (i, *level))
    }

    /// Whether agents must not learn of this workspace, by choice of the person or of its owners.
    pub(super) fn hides(&self, workspace: WorkspaceId) -> bool {
        self.workspaces.contains(&workspace) || self.closed.contains(&workspace)
    }

    /// Resolve direct and indirect targets before asking and again before running.
    pub(super) fn target(&self, app: &App, spec: &ActionSpec, args: &Value) -> Option<Target> {
        let mut target = Target::current(app);
        if target.workspace.is_some_and(|w| self.hides(w)) && !matches!(spec.name, "workspaces.list" | "preferences.get") {
            return None;
        }
        target.channel = field(args, "channel");
        if target.channel.is_some_and(|c| self.channels.contains(&c))
            || field::<WorkspaceId>(args, "workspace").is_some_and(|w| self.hides(w))
        {
            return None;
        }
        if let Some(document) = DOCUMENTS.iter().find_map(|key| field::<Uuid>(args, key)) {
            let home = app.home.as_ref()?;
            if home.store.is_list_removed(ListId(document)) {
                return None;
            }
            match self.owner(app, document) {
                Some(Some(channel)) => {
                    // Bind the owning channel to the target and check current access even when no
                    // channel is excluded, so losing the channel blocks in-flight reads.
                    if self.channels.contains(&channel)
                        || home.store.channel(channel).is_none()
                        || !super::visible(app, target.workspace, Some(channel))
                    {
                        return None;
                    }
                    target.channel.get_or_insert(channel);
                }
                Some(None) => {}
                None if DOCUMENT_READS.contains(&spec.name) => {}
                // Refuse unknown documents when channels are excluded because item and comment
                // replies do not include the owning channel. Allow direct reads by ID when nothing
                // is excluded so normal agent workflows do not require an extra `lists.get` first.
                None if !self.channels.is_empty() => return None,
                None => {}
            }
        }
        if spec.name == "messages.link" {
            // The action can construct a URL for any ID. Unknown and excluded IDs must both fail.
            app.home.as_ref()?.store.channel(target.channel?)?;
        }
        if spec.effect != Effect::Read {
            // One scan covers every field that can name a conversation, also inside lists, links and
            // objects, so a new action needs no line here.
            if self.names_hidden(args) {
                return None;
            }
            let Some(home) = &app.home else {
                // Without an open workspace, only changes to the account or the app can work, such as
                // opening a workspace. Nobody can check an item of a workspace here.
                return ITEMS.iter().all(|key| args[*key].is_null()).then_some(target);
            };
            if let Some(channels) = field::<Vec<ChannelId>>(args, "default_channels")
                && channels.iter().any(|c| self.channels.contains(c))
            {
                return None;
            }
            if let Some(group) = field(args, "group")
                && home.store.group(group)?.default_channels.iter().any(|c| self.channels.contains(c))
            {
                return None;
            }
            if !self.channels.is_empty()
                && let Some(files) = field::<Vec<rivet_core::FileId>>(args, "files")
            {
                for file in files.into_iter().filter(|file| !self.uploads.contains(file)) {
                    if self.channels.contains(&home.files.origin_for(file)?.channel) {
                        return None;
                    }
                }
            }
            if let Some(message) = field(args, "message") {
                // The window holds only recent messages. An agent can also have read an older one.
                let source = actions::messages::find_channel_for_message(home, message).or_else(|| self.seen.get(&message.0)?.channel);
                // To show a message that nobody loaded yet, the window asks the server for it.
                let source = source.or(target.channel.filter(|_| spec.effect == Effect::Window))?;
                if self.channels.contains(&source) {
                    return None;
                }
                target.channel.get_or_insert(source);
            }
            if let Some(id) = field(args, "scheduled") {
                target.channel = Some(home.store.scheduled_message(id)?.channel);
            }
            if let Some(id) = field(args, "bookmark") {
                // A bookmark request names only the bookmark.
                let shown = home.store.bookmark(id).map(|bookmark| bookmark.channel);
                target.channel = Some(shown.or_else(|| self.seen.get(&id.0)?.channel)?);
            }
            if let Some(id) = field(args, "reminder") {
                target.channel = home.store.reminder(id)?.channel;
            }
            if let Some(id) = field(args, "file").filter(|file| !self.uploads.contains(file)) {
                // A file can have several shares. Choose a stable visible one for the approval and reply.
                target.channel = Some(
                    home.files
                        .share_channels(id)
                        .filter(|&channel| home.store.channel(channel).is_some() && super::visible(app, target.workspace, Some(channel)))
                        .min()?,
                );
            }
            // An agent can join a public channel or open it, although this person is not in it.
            if target.channel.is_some_and(|c| self.channels.contains(&c) || self.channel_title(app, c).is_none()) {
                return None;
            }
        }
        if !matches!(spec.name, "workspaces.list" | "preferences.get") && !super::visible(app, target.workspace, target.channel) {
            return None;
        }
        Some(target)
    }

    /// Whether any text in these arguments names a hidden conversation or workspace.
    fn names_hidden(&self, args: &Value) -> bool {
        match args {
            Value::Object(fields) => fields.values().any(|value| self.names_hidden(value)),
            Value::Array(items) => items.iter().any(|value| self.names_hidden(value)),
            Value::String(text) => self.hidden_text(text),
            _ => false,
        }
    }

    /// Whether a text holds the ID of a hidden conversation or workspace, also inside a link.
    fn hidden_text(&self, text: &str) -> bool {
        if self.channels.is_empty() && self.workspaces.is_empty() && self.closed.is_empty() {
            return false;
        }
        text.split(|c: char| !c.is_ascii_hexdigit() && c != '-')
            .filter_map(|part| Uuid::parse_str(part).ok())
            .any(|id| self.channels.contains(&ChannelId(id)) || self.hides(WorkspaceId(id)))
    }

    /// Whether the target of a change that has started is still open to agents.
    ///
    /// The change itself can remove its own target, such as a deleted message. So this doesn't look
    /// for the target again.
    pub(super) fn still_open(&self, app: &App, target: Target) -> bool {
        target.account == Target::current(app).account
            && !target.workspace.is_some_and(|id| self.hides(id))
            && !target.channel.is_some_and(|id| self.channels.contains(&id))
    }

    /// Remembers a file that an agent uploaded, so that its next message can share the file.
    pub(super) fn uploaded(&mut self, data: &Value) {
        self.uploads.extend(field::<rivet_core::FileId>(data, "id"));
    }

    /// Remembers the messages and names in an answer for the questions about later changes.
    pub(super) fn notice(&mut self, data: &Value) {
        match data {
            Value::Array(rows) => rows.iter().for_each(|row| self.notice(row)),
            Value::Object(fields) => {
                fields.values().filter(|value| value.is_object() || value.is_array()).for_each(|value| self.notice(value));
                let Some(id) = field::<Uuid>(data, "id") else { return };
                let message = data["author"].is_string() && data["text"].is_string();
                let label = if message {
                    data["text"].as_str()
                } else {
                    let names = ["display_name", "name", "title", "handle", "email", "text"];
                    let name = names.iter().find_map(|key| data[*key].as_str()).filter(|s| !s.is_empty());
                    // An invite without an address is a link that several people can use.
                    name.or_else(|| data["uses"].is_i64().then_some("An invite link"))
                };
                if let Some(label) = label {
                    if self.seen.len() >= MAX_SEEN {
                        self.seen.clear();
                    }
                    self.seen.insert(id, Seen { channel: field(data, "channel"), message, label: label.to_owned() });
                }
            }
            _ => {}
        }
    }

    /// The name of an item that this window or an agent has seen. The window is right more often,
    /// because events keep it up to date.
    fn name(&self, app: &App, id: Uuid) -> Option<String> {
        if let Some(entry) = app.workspaces.iter().find(|entry| entry.workspace.id.0 == id) {
            return Some(entry.workspace.name.clone());
        }
        let home = app.home.as_ref()?;
        // A display name is often a first name, which two people can share, so show the full name too.
        let shown = home.store.member(rivet_core::MemberId(id)).map(|member| match member.full_name.trim() {
            full if full.is_empty() || full == member.display_name => member.display_name.clone(),
            full => format!("{full} ({})", member.display_name),
        });
        let shown = shown.or_else(|| home.store.channel(ChannelId(id)).map(|entry| home.channel_title(&entry.channel)));
        let shown = shown.or_else(|| home.store.group(rivet_core::GroupId(id)).map(|group| group.name.clone()));
        let shown = shown.or_else(|| home.store.list(ListId(id)).map(|list| list.name.clone()));
        let shown = shown.or_else(|| home.store.bookmark(BookmarkId(id)).map(|bookmark| bookmark.title.clone()));
        shown.or_else(|| self.message(app, MessageId(id))).or_else(|| self.seen.get(&id).map(|seen| seen.label.clone()))
    }

    /// The title of a conversation that this person is in, or of a public channel that an agent has
    /// read about.
    fn channel_title(&self, app: &App, id: ChannelId) -> Option<String> {
        let home = app.home.as_ref()?;
        let joined = home.store.channel(id).map(|entry| home.channel_title(&entry.channel));
        joined.or_else(|| self.seen.get(&id.0).filter(|seen| seen.channel.is_none()).map(|seen| seen.label.clone()))
    }

    /// The text of a message that this window or an agent has read.
    fn message(&self, app: &App, id: MessageId) -> Option<String> {
        let home = app.home.as_ref()?;
        let shown = actions::messages::find_channel_for_message(home, id).and_then(|channel| home.store.find_message(channel, None, id));
        let text = shown.map(|message| message.text.clone());
        text.or_else(|| self.seen.get(&id.0).filter(|seen| seen.message).map(|seen| seen.label.clone()))
    }

    /// The channel of a document, or `None` if neither the window nor an agent has seen it.
    fn owner(&self, app: &App, document: Uuid) -> Option<Option<ChannelId>> {
        let shown = app.home.as_ref().and_then(|home| home.store.list(ListId(document))).map(|list| list.channel);
        shown.or_else(|| self.owners.get(&document).copied())
    }

    /// The result of a change, unless it names something hidden.
    ///
    /// # Errors
    /// Returns an error that says the change was made, so that an agent doesn't repeat it.
    pub(super) fn result(&self, data: Value) -> Result<Value, ActionError> {
        self.visible(data).map_err(|_| {
            ActionError::new(
                ActionErrorCode::ResultHidden,
                "Rivet made the change. The result names something that agents cannot see. Do not repeat the change.",
            )
        })
    }

    /// Remembers the channels of the documents in an answer, before hidden ones are removed.
    pub(super) fn learn(&mut self, data: &Value) {
        let mut note = |row: &Value| {
            if let Some(id) = field::<Uuid>(row, "id") {
                if self.owners.len() >= MAX_OWNERS {
                    self.owners.clear();
                }
                self.owners.insert(id, field(row, "channel"));
            }
        };
        for key in DOCUMENTS {
            note(&data[key]);
        }
        for row in data["lists"].as_array().into_iter().flatten() {
            note(&row["list"]);
        }
        for row in data["canvases"].as_array().into_iter().flatten() {
            note(row);
        }
        for row in data["hits"].as_array().into_iter().flatten() {
            note(&row["canvas"]);
        }
    }

    /// Omit hidden records as a unit so their sibling fields cannot identify the conversation.
    pub(super) fn visible(&self, mut data: Value) -> Result<Value, ActionError> {
        if self.channels.is_empty() && self.workspaces.is_empty() && self.closed.is_empty() {
            return Ok(data);
        }
        if field::<WorkspaceId>(&data, "current").is_some_and(|w| self.hides(w)) {
            data["current"] = Value::Null;
        }
        // A file and the conversation that grants access to it are in different arrays.
        let files = data["files"].is_array() && !self.channels.is_empty();
        if !self.retain(&mut data) {
            return Err(missing());
        }
        if !self.channels.is_empty() {
            Self::visible_counts(&mut data);
        }
        if files {
            Self::shared_files(&mut data);
        }
        Ok(data)
    }

    /// Restrict totals to the returned rows whenever a global count would reveal private activity.
    pub(super) fn visible_counts(data: &mut Value) {
        if data.get("unread_activity").is_some() {
            let unread = data["items"].as_array().into_iter().flatten().filter(|item| item["unread"] == true).count();
            data["unread_activity"] = Value::from(unread);
        }
        if data.get("unread_threads").is_some() {
            // The server total includes threads outside this page, including excluded channels.
            let unread = data["threads"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(data.get("thread"))
                .filter(|thread| thread["unread"].as_i64().is_some_and(|n| n > 0))
                .count();
            data["unread_threads"] = Value::from(unread);
        }
    }

    /// A file loses its metadata with its last visible share.
    pub(super) fn shared_files(data: &mut Value) {
        let shared: HashSet<rivet_core::FileId> =
            data["shares"].as_array().into_iter().flatten().filter_map(|s| field(s, "file")).collect();
        if let Some(rows) = data["files"].as_array_mut() {
            let count = rows.len();
            rows.retain(|row| field::<rivet_core::FileId>(row, "id").is_some_and(|id| shared.contains(&id)));
            if rows.len() != count {
                data["next"] = Value::Null;
            }
        }
    }

    /// Arrays are lists of independent records. A nested object belongs to the surrounding record.
    fn retain(&self, value: &mut Value) -> bool {
        match value {
            Value::Object(obj) => {
                // Only pass a server cursor through when its page has no excluded records.
                let mut changed = false;
                for (key, item) in obj.iter_mut() {
                    let count = item.as_array().map(Vec::len);
                    if !self.retain(item) {
                        if key == "next" {
                            *item = Value::Null;
                            continue;
                        }
                        return false;
                    }
                    changed |= count != item.as_array().map(Vec::len);
                }
                if changed {
                    obj.remove("next_offset");
                    if let Some(cursor) = obj.get_mut("next") {
                        *cursor = Value::Null;
                    }
                }
                true
            }
            Value::Array(rows) => {
                rows.retain_mut(|row| self.retain(row));
                true
            }
            Value::String(text) => !self.hidden_text(text),
            _ => true,
        }
    }
}

/// Do not distinguish a refused target from an absent one.
pub(super) fn missing() -> ActionError {
    ActionError::not_found("Rivet could not find that item. Read it or search for it first, then try again.")
}

/// Whether the owners of this workspace turned agents off for its members.
///
/// The server sends the setting, and the app follows it. A changed client can ignore it.
pub(crate) fn closed(app: &App, workspace: WorkspaceId) -> bool {
    // A workspace from the disk cache can be older than the list, so either one is enough to close it.
    let open = app.home.as_ref().map(|home| home.store.workspace());
    open.into_iter()
        .chain(app.workspaces.iter().map(|entry| &entry.workspace))
        .any(|known| known.id == workspace && !known.settings.local_agents)
}

/// Copies the choices of all owners into the book, so that it can check an answer without the app.
pub(super) fn follow_owners(app: &mut App) {
    let open = app.home.as_ref().map(|home| home.store.workspace().id);
    let known = app.workspaces.iter().map(|entry| entry.workspace.id).chain(open);
    let found = known.filter(|id| closed(app, *id)).collect();
    app.agents.book.closed = found;
}

/// The error for a target that an agent may not see. It names the owners' choice, but never a
/// choice of the person.
pub(super) fn absent(app: &App) -> ActionError {
    match Target::current(app).workspace {
        Some(id) if closed(app, id) && !app.agents.book.workspaces.contains(&id) => ActionError::new(
            ActionErrorCode::NotAllowed,
            "An owner of this workspace turned agents off in Rivet. Only an owner can turn them on.",
        ),
        _ => missing(),
    }
}

/// The person or the level of the agent refused a change. This says nothing about the target.
pub(super) fn refused(level: Level) -> ActionError {
    let advice = match level {
        Level::Blocked => return missing(),
        Level::Read => "This agent can only read. The person can change that in Preferences > Agents.",
        Level::Ask | Level::Act => "The person did not allow this change. Do not repeat it unless they ask you to.",
    };
    ActionError::new(ActionErrorCode::NotAllowed, advice)
}

/// Most texts to remember for one draft while its saves keep failing.
const MAX_DRAFT_TEXTS: usize = 8;
/// Most changes with a key to remember, from all agents.
const MAX_REPEATS: usize = 64;

/// A change with a key, kept so that the same call doesn't make it twice.
pub(super) struct Repeat {
    /// The grant of the agent that made the call.
    agent: usize,
    /// The action from the registry.
    action: &'static str,
    /// The key from the agent.
    key: String,
    /// The input as the agent sent it. Its names can stand for something else after the change.
    given: Option<Value>,
    /// The whole input, with IDs in place of names. The same key with other input is a mistake.
    arguments: Value,
    /// Where the change went.
    target: Target,
    /// The result, or `None` while nobody knows whether the change was made.
    answer: Option<Value>,
}

/// One modal at most. It owns the only arguments that its answer could run.
pub(crate) struct Question {
    /// The peer stays attached to its socket until the question finishes.
    pub(super) peer: Peer,
    /// New clients get a connection question before their first call.
    pub(super) job: Option<Job>,
    /// None for a new connection, otherwise the level at the time of the question.
    pub(crate) level: Option<Level>,
    /// Authority and destination before waiting.
    pub(super) target: Target,
    /// A monotonic deadline is unaffected by a clock change.
    pub(super) deadline: Instant,
    /// Complete plain text, including all arguments for a change.
    pub detail: String,
    /// The two labels shown separately from trusted instructions.
    pub agent: Agent,
    /// A stale press must never answer the next question.
    pub id: Uuid,
}

/// A test of the connection from the Preferences page.
pub(crate) enum Test {
    /// It has not ended yet.
    Running,
    /// What it found.
    Done(super::Connection),
}

/// Runtime state belongs to this window. Only the book goes to disk.
#[derive(Default)]
pub(crate) struct Agents {
    /// Decisions and recent activity.
    pub book: Book,
    /// An ordered background writer.
    saver: Option<Saver<Book>>,
    /// One weak handle per open stream. Disconnect needs no separate queue entry.
    pub(super) connected: Vec<std::sync::Weak<Wait>>,
    /// Current modal.
    pub question: Option<Question>,
    /// The last agent that tried to connect.
    pub(super) last: Option<super::Contact>,
    /// Where the installed app is, for the settings to copy. It does not change while the app runs.
    pub(crate) program: Option<PathBuf>,
    /// The agent app whose settings the page shows.
    pub(crate) guide: super::Client,
    /// The last test of the connection, or `None` before the first one.
    pub(crate) test: Option<Test>,
    /// Limit interruptions even from a client that keeps changing its name.
    pub(super) prompts: super::protocol::Rate,
    /// Select the history view in Preferences.
    pub history_open: bool,
    /// The texts that agents saved or tried to save as a draft in each place, oldest first. Other
    /// unsent text is the person's.
    pub(crate) drafts: HashMap<Place, Vec<String>>,
    /// Recent changes with a key, oldest first. Their results stay in memory only.
    repeats: VecDeque<Repeat>,
}

impl Agents {
    /// Read before opening the window. An unusable file grants no access.
    pub(crate) fn load(path: Option<PathBuf>) -> Self {
        let book = path.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Self { book, saver: path.map(Saver::new), program: super::setup::program(), ..Default::default() }
    }

    /// Save an independent snapshot without blocking the UI.
    pub(crate) fn save(&self) {
        if let Some(saver) = &self.saver {
            saver.save(self.book.clone())
        }
    }

    /// The demo can hold a connection without starting a server.
    pub(crate) fn connected(&self) -> bool {
        !self.connected.is_empty()
    }

    /// The input with IDs of an earlier call that this one repeats word for word, or `None`.
    ///
    /// The first call can rename the item that its own input names, so a repeat must not look again.
    pub(super) fn resolved(&self, agent: usize, job: &Job) -> Option<Value> {
        let earlier = self.repeats.iter().find(|r| r.agent == agent && r.action == job.spec.name && Some(&r.key) == job.key.as_ref())?;
        (earlier.given == job.given).then(|| earlier.arguments.clone())
    }

    /// The answer to a call that repeats an earlier change, or `None` for a new change.
    pub(super) fn repeated(&self, app: &App, agent: usize, job: &Job) -> Option<Result<Value, ActionError>> {
        let key = job.key.as_ref()?;
        let earlier = self.repeats.iter().find(|r| r.agent == agent && r.action == job.spec.name && r.key == *key)?;
        if earlier.arguments != job.arguments {
            return Some(Err(ActionError::invalid("This key belongs to a call with other arguments. Use a new key.")));
        }
        let now = Target::current(app);
        if (earlier.target.account, earlier.target.workspace) != (now.account, now.workspace) || !self.book.still_open(app, earlier.target)
        {
            return Some(Err(missing()));
        }
        match &earlier.answer {
            Some(answer) => Some(self.book.result(answer.clone())),
            // The server itself refuses a second message with the same key.
            None if SERVER_KEYS.contains(&job.spec.name) => None,
            None => Some(Err(ActionError::new(
                ActionErrorCode::Unsure,
                "The first call with this key has no known result. Check whether the change was made before you use a new key.",
            ))),
        }
    }

    /// Remembers that a change with a key started.
    pub(super) fn started(&mut self, agent: usize, job: &Job, target: Target) {
        let Some(key) = &job.key else { return };
        self.repeats.retain(|r| (r.agent, r.action, &r.key) != (agent, job.spec.name, key));
        if self.repeats.len() >= MAX_REPEATS {
            self.repeats.pop_front();
        }
        self.repeats.push_back(Repeat {
            agent,
            action: job.spec.name,
            key: key.clone(),
            given: job.given.clone(),
            arguments: job.arguments.clone(),
            target,
            answer: None,
        });
    }

    /// Keeps the result of a change with a key. A change that certainly failed can run again.
    pub(super) fn ended(&mut self, agent: usize, job: &Job, result: &Result<Value, ActionError>) {
        let Some(key) = &job.key else { return };
        let Some(index) = self.repeats.iter().position(|r| (r.agent, r.action, &r.key) == (agent, job.spec.name, key)) else { return };
        match result {
            Ok(answer) => self.repeats[index].answer = Some(answer.clone()),
            Err(error) if !unsure(error) => {
                self.repeats.remove(index);
            }
            Err(_) => {}
        }
    }

    /// Notes that an agent starts to save `text` as the draft in `place`. The earlier texts stay,
    /// because the save can fail. Returns whether `text` is new there, for [`Self::draft_saved`].
    pub(crate) fn draft_started(&mut self, place: Place, text: &str) -> bool {
        let texts = self.drafts.entry(place).or_default();
        if texts.iter().any(|known| known == text) {
            return false;
        }
        // A forgotten text counts as the person's, so the limit can only protect more.
        if texts.len() >= MAX_DRAFT_TEXTS {
            texts.remove(0);
        }
        texts.push(text.to_owned());
        true
    }

    /// Keeps the text of a saved draft and forgets the ones before it. Forgets a `new` text whose
    /// save certainly failed. When nobody knows the result, every text stays.
    pub(crate) fn draft_saved(&mut self, place: Place, text: &str, new: bool, result: Result<(), &ActionError>) {
        let Some(texts) = self.drafts.get_mut(&place) else { return };
        let Some(index) = texts.iter().position(|known| known == text) else { return };
        match result {
            Ok(()) => drop(texts.drain(..index)),
            Err(error) if new && !unsure(error) => drop(texts.remove(index)),
            Err(_) => {}
        }
    }

    /// Bound disk use even during a long session.
    pub(super) fn record(&mut self, entry: Entry) {
        self.book.history.push_front(entry);
        self.book.history.truncate(100);
        self.save();
    }
}

/// Actions whose server method refuses a second message with the same key.
const SERVER_KEYS: [&str; 2] = ["messages.send", "messages.forward"];

/// Whether a failed change can still have reached the server.
pub(super) fn unsure(error: &ActionError) -> bool {
    matches!(
        error.code,
        ActionErrorCode::Api(ErrorCode::Unreachable | ErrorCode::Internal | ErrorCode::Unknown)
            | ActionErrorCode::WindowClosed
            | ActionErrorCode::WorkspaceChanged
            | ActionErrorCode::SignedOut
    )
}

/// Gives a message the key of its call, so that the server also refuses a repeat after a restart.
///
/// The hash keeps the keys of two agents apart.
pub(super) fn server_key(job: &mut Job) {
    use sha2::{Digest, Sha256};
    let Some(key) = &job.key else { return };
    if !SERVER_KEYS.contains(&job.spec.name) || !job.arguments["nonce"].is_null() {
        return;
    }
    let agent = &job.peer.agent;
    // The name and the program hold no zero byte, so no other three texts give the same input.
    let digest = Sha256::digest(format!("{}\0{}\0{key}", agent.name, agent.program));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    job.arguments["nonce"] = serde_json::json!(uuid::Builder::from_random_bytes(bytes).into_uuid());
}

/// The whole text of a question: what happens, where, and with which people and items.
///
/// Returns `None` when the person could not judge the change from the text. JSON escapes control
/// characters. Refuse direction marks and never truncate a change.
pub(super) fn describe(app: &App, target: Target, job: &Job) -> Option<String> {
    let book = &app.agents.book;
    let mut args = serde_json::to_string_pretty(&job.arguments).ok()?;
    // A scheduled send or forward can reference a whole message by ID alone.
    // Rebuild this text on approval so a changed source invalidates the question.
    if let Some(id) = field(&job.arguments, "scheduled") {
        let scheduled = app.home.as_ref()?.store.scheduled_message(id)?;
        args.push_str(&format!("\nScheduled message\n{}", serde_json::to_string_pretty(scheduled).ok()?));
    }
    if let Some(id) = field(&job.arguments, "message") {
        args.push_str(&format!("\nOriginal message\n{}", serde_json::to_string(&book.message(app, id)?).ok()?));
    }
    // An ID alone says nothing about who loses an invite, so the agent must list the invites first.
    if let Some(id) = field(&job.arguments, "invite") {
        book.name(app, id)?;
    }
    let mut ids = Vec::new();
    item_ids(&job.arguments, &mut ids);
    let names: Vec<_> = ids
        .into_iter()
        .filter(|id| Some(*id) != field(&job.arguments, "message"))
        .filter_map(|id| Some(format!("{id} is {}", serde_json::to_string(&book.name(app, id)?).ok()?)))
        .collect();
    if !names.is_empty() {
        args.push_str(&format!("\nPeople and items\n{}", names.join("\n")));
    }
    if args.chars().count() > 32_000 || args.chars().any(|c| c != '\n' && unsafe_char(c)) {
        return None;
    }
    let mut place = match &app.home {
        Some(home) => home.store.workspace().name.clone(),
        None => "No workspace is open".to_owned(),
    };
    if let Some(id) = target.channel {
        place.push_str(" / ");
        place.push_str(&book.channel_title(app, id)?);
    }
    if !plain(&place, 512) {
        return None;
    }
    Some(format!("{}\n{}\n{}", job.spec.description, place, args))
}

/// Collects each different ID in the arguments, in order.
fn item_ids(value: &Value, ids: &mut Vec<Uuid>) {
    match value {
        Value::Object(fields) => fields.values().for_each(|value| item_ids(value, ids)),
        Value::Array(items) => items.iter().for_each(|value| item_ids(value, ids)),
        Value::String(text) => {
            if let Ok(id) = Uuid::parse_str(text)
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
        _ => {}
    }
}
