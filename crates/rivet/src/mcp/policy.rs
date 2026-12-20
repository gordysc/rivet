//! Local decisions, the single effect check, and the view of Rivet that agents may see.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use rivet_core::{AccountId, ChannelId, ListId, MessageId, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{Job, Peer, Wait};
use crate::actions::{self, ActionError, ActionSpec, Effect};
use crate::app::App;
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
            (Self::Blocked, _) | (_, Effect::Window | Effect::Local) => Refuse,
            (_, Effect::Read) => Allow,
            (Self::Read, _) => Refuse,
            (_, Effect::Destroy | Effect::Access) => Confirm,
            (Self::Ask, Effect::Write | Effect::Send) => Confirm,
            (Self::Act, Effect::Write | Effect::Send) => Allow,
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
/// Reads whose answer names the document's channel, so the answer itself can be checked.
const DOCUMENT_READS: [&str; 2] = ["lists.get", "canvases.get"];
/// Most documents to remember. After that, an agent must read a document again first.
const MAX_OWNERS: usize = 4096;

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
}

impl Book {
    /// Find the grant by both parts of the identity.
    pub(crate) fn grant(&self, agent: &Agent) -> Option<(usize, Level)> {
        self.grants.iter().enumerate().find(|(_, (a, _))| a == agent).map(|(i, (_, level))| (i, *level))
    }

    /// Resolve direct and indirect targets before asking and again before running.
    pub(super) fn target(&self, app: &App, spec: &ActionSpec, args: &Value) -> Option<Target> {
        let mut target = Target::current(app);
        if target.workspace.is_some_and(|w| self.workspaces.contains(&w)) && !matches!(spec.name, "workspaces.list" | "preferences.get") {
            return None;
        }
        target.channel = field(args, "channel");
        if target.channel.is_some_and(|c| self.channels.contains(&c))
            || field::<WorkspaceId>(args, "workspace").is_some_and(|w| self.workspaces.contains(&w))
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
            let home = app.home.as_ref()?;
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
                for file in files {
                    if self.channels.contains(&home.files.origin_for(file)?.channel) {
                        return None;
                    }
                }
            }
            if let Some(message) = field(args, "message") {
                let source = actions::messages::find_channel_for_message(home, message)?;
                if self.channels.contains(&source) {
                    return None;
                }
                target.channel.get_or_insert(source);
            }
            if let Some(id) = field(args, "scheduled") {
                target.channel = Some(home.store.scheduled_message(id)?.channel);
            }
            if let Some(id) = field(args, "reminder") {
                target.channel = home.store.reminder(id)?.channel;
            }
            if let Some(id) = field(args, "file") {
                // A file can have several shares. Choose a stable visible one for the approval and reply.
                target.channel = Some(
                    home.files
                        .share_channels(id)
                        .filter(|&channel| home.store.channel(channel).is_some() && super::visible(app, target.workspace, Some(channel)))
                        .min()?,
                );
            }
            if target.channel.is_some_and(|c| self.channels.contains(&c) || home.store.channel(c).is_none()) {
                return None;
            }
        }
        if !matches!(spec.name, "workspaces.list" | "preferences.get") && !super::visible(app, target.workspace, target.channel) {
            return None;
        }
        Some(target)
    }

    /// The channel of a document, or `None` if neither the window nor an agent has seen it.
    fn owner(&self, app: &App, document: Uuid) -> Option<Option<ChannelId>> {
        let shown = app.home.as_ref().and_then(|home| home.store.list(ListId(document))).map(|list| list.channel);
        shown.or_else(|| self.owners.get(&document).copied())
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
        if self.channels.is_empty() && self.workspaces.is_empty() {
            return Ok(data);
        }
        if field::<WorkspaceId>(&data, "current").is_some_and(|w| self.workspaces.contains(&w)) {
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
            Value::String(text) => !text
                .split(|c: char| !c.is_ascii_hexdigit() && c != '-')
                .filter_map(|part| Uuid::parse_str(part).ok())
                .any(|id| self.channels.contains(&ChannelId(id)) || self.workspaces.contains(&WorkspaceId(id))),
            _ => true,
        }
    }
}

/// Do not distinguish a refused target from an absent one.
pub(super) fn missing() -> ActionError {
    ActionError::not_found("Rivet could not find that item. Check access and try again.")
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
    /// Limit interruptions even from a client that keeps changing its name.
    pub(super) prompts: super::protocol::Rate,
    /// Select the history view in Preferences.
    pub history_open: bool,
}

impl Agents {
    /// Read before opening the window. An unusable file grants no access.
    pub(crate) fn load(path: Option<PathBuf>) -> Self {
        let book = path.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Self { book, saver: path.map(Saver::new), ..Default::default() }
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

    /// Bound disk use even during a long session.
    pub(super) fn record(&mut self, entry: Entry) {
        self.book.history.push_front(entry);
        self.book.history.truncate(100);
        self.save();
    }
}

/// JSON escapes control characters. Refuse direction marks and never truncate a change.
pub(super) fn describe(app: &App, target: Target, job: &Job) -> Option<String> {
    let home = app.home.as_ref()?;
    let mut args = serde_json::to_string_pretty(&job.arguments).ok()?;
    // A scheduled send or forward can reference a whole message by ID alone.
    // Rebuild this text on approval so a changed source invalidates the question.
    if let Some(id) = field(&job.arguments, "scheduled") {
        let scheduled = home.store.scheduled_message(id)?;
        args.push_str(&format!("\nScheduled message\n{}", serde_json::to_string_pretty(scheduled).ok()?));
    }
    if job.spec.name == "messages.forward" {
        let id = field(&job.arguments, "message")?;
        let source = actions::messages::find_channel_for_message(home, id)?;
        let message = home.store.find_message(source, None, id)?;
        args.push_str(&format!("\nOriginal message\n{}", serde_json::to_string(&message.text).ok()?));
    }
    if args.chars().count() > 32_000 || args.chars().any(|c| c != '\n' && unsafe_char(c)) {
        return None;
    }
    let mut place = home.store.workspace().name.clone();
    if let Some(id) = target.channel {
        let channel = &home.store.channel(id)?.channel;
        place.push_str(" / ");
        place.push_str(&home.channel_title(channel));
    }
    if !plain(&place, 512) {
        return None;
    }
    Some(format!("{}\n{}\n{}", job.spec.description, place, args))
}
