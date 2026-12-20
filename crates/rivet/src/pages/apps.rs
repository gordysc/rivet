//! Workspace apps, bot tokens, and incoming webhooks management dialog.

mod commands;

use std::collections::{BTreeMap, HashMap, HashSet};

use rivet_core::account::Secret;
use rivet_core::apps::{
    BotApp, BotScope, BotTokenInfo, Create, CreateToken, CreateWebhook, CreatedBotToken, CreatedWebhook, ListOutput, MAX_DESCRIPTION,
    MAX_LABEL, MAX_NAME, RotateWebhook, TokenList, Update, WebhookInfo, WebhookList, check_description, check_label, check_name,
    normalize_scopes,
};
use rivet_core::channel::{Browse, BrowseFilter, BrowseOutput, Channel, ChannelKind};
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ApiError, BotAppId, BotTokenId, ChannelId, ErrorCode, WebhookId};
use rune::{El, Key, Mods, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, Callout, Checkbox, ControlSize, Dialog, Kit, SegmentedControl, TextInput};

use crate::app::{App, Home};
use crate::icons;
use crate::ui::dialogs::Confirm;
use crate::ui::{Ui, dialogs, settings, time, widgets};

/// Width of the workspace apps manager dialog at standard window sizes.
const MANAGER_WIDTH: f32 = 740.0;

/// Placeholder `curl` example for posting to an incoming webhook.
///
/// Uses placeholder path segments so no real webhook URL or secret is ever logged, saved, or copied
/// from this snippet.
pub const WEBHOOK_CURL_EXAMPLE: &str = "curl -X POST \"https://your-server/hooks/WEBHOOK_ID/WEBHOOK_SECRET\" \\\n  -H \"Content-Type: application/json\" \\\n  -d '{\"text\":\"Deploy finished\"}'";

/// Workspace-scoped UI state for managing workspace apps, bot tokens, and incoming webhooks.
#[derive(Default)]
pub struct AppsState {
    /// Open modal dialog, or `None` when closed.
    pub manager: Option<AppsManager>,
    /// Apps returned by the latest `apps.list` call in this workspace.
    pub apps: Vec<BotApp>,
    /// Whether `apps.list` has succeeded at least once in this session.
    pub loaded: bool,
    /// Whether an `apps.list` call is currently in flight.
    pub loading: bool,
    /// Error from the latest failed `apps.list` call, if any.
    pub error: Option<String>,
    /// Whether the server answered `Forbidden` when loading apps.
    pub forbidden: bool,
    /// Cached channel names learned from `channels.browse` for unjoined public channels.
    pub channel_names: HashMap<ChannelId, String>,
    /// Monotonic counter assigning unique IDs to requests and opened editors.
    next_id: u64,
    /// Generation ID matching the active `apps.list` request.
    list_request: u64,
    /// Generation ID matching the active background missing-channel-name lookup.
    channel_lookup_request: u64,
}

impl AppsState {
    /// Whether the workspace apps dialog is currently open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.manager.is_some()
    }

    /// Clears every one-time secret currently held in memory.
    pub fn clear_secrets(&mut self) {
        if let Some(manager) = &mut self.manager {
            manager.clear_secrets();
        }
    }

    /// Whether any one-time bot token or webhook URL secret is currently held in memory.
    #[must_use]
    pub fn has_revealed_secret(&self) -> bool {
        self.manager.as_ref().is_some_and(AppsManager::has_revealed_secret)
    }

    /// Allocates the next monotonic request or editor identifier.
    fn alloc_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    /// Inserts or replaces `app` in [`Self::apps`], keeping newest apps first.
    pub(crate) fn upsert_app(&mut self, app: BotApp) {
        if let Some(existing) = self.apps.iter_mut().find(|known| known.id == app.id) {
            *existing = app;
        } else {
            self.apps.insert(0, app);
        }
    }

    /// Opens the apps list with preloaded apps, for demo scenes and snapshots.
    pub fn show_list_demo(&mut self, apps: Vec<BotApp>, query: &str) {
        self.apps = apps;
        self.loaded = true;
        self.loading = false;
        self.error = None;
        self.forbidden = false;
        self.manager = Some(AppsManager { query: TextEdit::new(query), return_focus: None, mode: AppsMode::List });
    }

    /// Opens the apps dialog in its initial loading state, for demo scenes and snapshots.
    pub fn show_loading_demo(&mut self) {
        self.apps.clear();
        self.loaded = false;
        self.loading = true;
        self.error = None;
        self.forbidden = false;
        self.manager = Some(AppsManager { query: TextEdit::default(), return_focus: None, mode: AppsMode::List });
    }

    /// Opens the apps dialog showing a load error with "Try again", for demo scenes and snapshots.
    pub fn show_error_demo(&mut self, error: &str) {
        self.apps.clear();
        self.loaded = false;
        self.loading = false;
        self.error = Some(error.to_owned());
        self.forbidden = false;
        self.manager = Some(AppsManager { query: TextEdit::default(), return_focus: None, mode: AppsMode::List });
    }

    /// Opens the apps dialog in its no-permission state, for demo scenes and snapshots.
    pub fn show_no_permission_demo(&mut self) {
        self.apps.clear();
        self.loaded = false;
        self.loading = false;
        self.error = None;
        self.forbidden = true;
        self.manager = Some(AppsManager { query: TextEdit::default(), return_focus: None, mode: AppsMode::List });
    }

    /// Opens the create/edit app form with prefilled fields and an optional name error, for demo scenes.
    pub fn show_form_demo(
        &mut self,
        editing: Option<BotAppId>,
        name: &str,
        description: &str,
        scopes: Vec<BotScope>,
        name_error: Option<&str>,
    ) {
        self.loaded = true;
        self.loading = false;
        self.error = None;
        self.forbidden = false;
        let mut form = AppForm::new(0, editing, None, name, description, scopes);
        form.name_error = name_error.map(str::to_owned);
        self.manager = Some(AppsManager { query: TextEdit::default(), return_focus: None, mode: AppsMode::Form(Box::new(form)) });
    }

    /// Opens an app's Tokens tab with preloaded tokens and an optional one-time revealed token, for demo scenes.
    pub fn show_tokens_demo(&mut self, apps: Vec<BotApp>, app_id: BotAppId, tokens: Vec<BotTokenInfo>, revealed: Option<RevealedToken>) {
        self.apps = apps;
        self.loaded = true;
        self.loading = false;
        self.error = None;
        self.forbidden = false;
        let mut detail = AppDetail::new(0, app_id, DetailTab::Tokens);
        detail.tokens = tokens;
        detail.tokens_loaded = true;
        detail.tokens_loading = false;
        detail.revealed_token = revealed;
        self.manager = Some(AppsManager { query: TextEdit::default(), return_focus: None, mode: AppsMode::Detail(Box::new(detail)) });
    }

    /// Opens an app's Webhooks tab with preloaded webhooks, an optional one-time URL, and optional open form.
    pub fn show_webhooks_demo(
        &mut self,
        apps: Vec<BotApp>,
        app_id: BotAppId,
        webhooks: Vec<WebhookInfo>,
        revealed: Option<RevealedWebhook>,
        open_form: bool,
        browsed_channels: Vec<Channel>,
    ) {
        self.apps = apps;
        self.loaded = true;
        self.loading = false;
        self.error = None;
        self.forbidden = false;
        let mut detail = AppDetail::new(0, app_id, DetailTab::Webhooks);
        detail.webhooks = webhooks;
        detail.webhooks_loaded = true;
        detail.webhooks_loading = false;
        detail.revealed_webhook = revealed;
        if open_form {
            let mut wf = WebhookForm::new(0, 0);
            wf.name = TextEdit::new("Release pipeline");
            wf.channel = browsed_channels.first().map(|ch| ch.id);
            wf.browsed_channels = browsed_channels;
            wf.loading_channels = false;
            detail.creating_webhook = Some(wf);
        }
        self.manager = Some(AppsManager { query: TextEdit::default(), return_focus: None, mode: AppsMode::Detail(Box::new(detail)) });
    }
}

/// State of the "Apps" modal dialog.
pub struct AppsManager {
    /// Live search query filtering the apps list.
    pub query: TextEdit,
    /// Element key to focus when closing the dialog, defaulting to `"workspace"`.
    pub return_focus: Option<String>,
    /// Active screen inside the dialog: list, create/edit form, or app detail.
    pub mode: AppsMode,
}

impl AppsManager {
    /// Clears any one-time secret currently held inside this dialog.
    fn clear_secrets(&mut self) {
        if let AppsMode::Detail(detail) = &mut self.mode {
            detail.clear_secrets();
        }
    }

    /// Whether any one-time secret is currently held inside this dialog.
    #[must_use]
    fn has_revealed_secret(&self) -> bool {
        match &self.mode {
            AppsMode::Detail(detail) => {
                detail.revealed_token.is_some() || detail.revealed_webhook.is_some() || detail.commands.secret.is_some()
            }
            AppsMode::List | AppsMode::Form(_) => false,
        }
    }
}

/// Active screen inside [`AppsManager`].
pub enum AppsMode {
    /// Searchable list of workspace apps (enabled and turned off).
    List,
    /// Form to create a new app or edit an existing one's name, description, and scopes.
    Form(Box<AppForm>),
    /// Detail view for one app: metadata, enable/disable, tokens, and incoming webhooks.
    Detail(Box<AppDetail>),
}

/// Active tab inside [`AppDetail`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailTab {
    /// Bot tokens belonging to this app.
    Tokens,
    /// Incoming webhooks belonging to this app.
    Webhooks,
    /// Slash commands and the interaction URL.
    Commands,
}

/// One newly created bot token shown once until the user dismisses or leaves the view.
///
/// [`token`](Self::token) is wrapped in [`Secret`], so `Debug` prints `Secret(…)` and never leaks it.
#[derive(Clone, Debug)]
pub struct RevealedToken {
    /// Stored metadata for the new token.
    pub info: BotTokenInfo,
    /// One-time bearer token secret.
    pub token: Secret,
}

/// One newly created or rotated incoming webhook URL shown once until dismissed or closed.
///
/// [`url`](Self::url) is wrapped in [`Secret`], so `Debug` prints `Secret(…)` and never leaks it.
#[derive(Clone, Debug)]
pub struct RevealedWebhook {
    /// Stored metadata for the webhook.
    pub info: WebhookInfo,
    /// Full one-time webhook URL (`{origin}/hooks/{id}/{secret}`), kept secret.
    pub url: Secret,
    /// `true` when produced by rotating an existing webhook, `false` when newly created.
    pub rotated: bool,
}

/// State of the create/edit workspace app form.
pub struct AppForm {
    /// Unique identifier for this opened form instance so late answers never touch another editor.
    editor_id: u64,
    /// `Some(id)` when editing an existing app, `None` when creating a new one.
    pub editing: Option<BotAppId>,
    /// App detail to return to on cancel or save, if opened from [`AppsMode::Detail`].
    pub return_to_detail: Option<BotAppId>,
    /// Initial trimmed name loaded into this editor, used to omit unchanged fields on update.
    initial_name: String,
    /// Initial trimmed description loaded into this editor, used to omit unchanged fields on update.
    initial_description: String,
    /// Initial normalized scopes loaded into this editor, used to omit unchanged scopes on update.
    initial_scopes: Vec<BotScope>,
    /// Whether the person has edited the name field since this editor opened.
    name_dirty: bool,
    /// Whether the person has edited the description field since this editor opened.
    description_dirty: bool,
    /// Whether the person has toggled any scope checkbox since this editor opened.
    scopes_dirty: bool,
    /// App display name input.
    pub name: TextEdit,
    /// Optional app description input.
    pub description: TextEdit,
    /// Selected [`BotScope`]s in canonical order.
    pub scopes: Vec<BotScope>,
    /// Inline validation or server error shown beside the Name field.
    pub name_error: Option<String>,
    /// Inline validation or server error shown beside the Description field.
    pub description_error: Option<String>,
    /// General server error not tied to one specific field.
    pub error: Option<String>,
    /// Whether `apps.create` or `apps.update` is currently in flight.
    pub busy: bool,
}

impl AppForm {
    /// Creates a new form prefilled with the given app attributes.
    fn new(
        editor_id: u64,
        editing: Option<BotAppId>,
        return_to_detail: Option<BotAppId>,
        name: &str,
        description: &str,
        scopes: Vec<BotScope>,
    ) -> Self {
        let scopes = normalize_scopes(&scopes);
        Self {
            editor_id,
            editing,
            return_to_detail,
            initial_name: name.trim().to_owned(),
            initial_description: description.trim().to_owned(),
            initial_scopes: scopes.clone(),
            name_dirty: false,
            description_dirty: false,
            scopes_dirty: false,
            name: TextEdit::new(name),
            description: TextEdit::new(description),
            scopes,
            name_error: None,
            description_error: None,
            error: None,
            busy: false,
        }
    }

    /// Updates untouched fields from a fresh server snapshot so concurrent edits by another admin
    /// (such as scope removals) appear without overwriting fields the person has already edited.
    fn sync_from_server(&mut self, fresh: &BotApp) {
        if self.busy {
            return;
        }
        if !self.name_dirty && self.name.text.trim() == self.initial_name {
            self.name = TextEdit::new(&fresh.name);
            self.initial_name = fresh.name.trim().to_owned();
        }
        if !self.description_dirty && self.description.text.trim() == self.initial_description {
            self.description = TextEdit::new(&fresh.description);
            self.initial_description = fresh.description.trim().to_owned();
        }
        let fresh_scopes = normalize_scopes(&fresh.scopes);
        if !self.scopes_dirty && normalize_scopes(&self.scopes) == self.initial_scopes {
            self.scopes = fresh_scopes.clone();
            self.initial_scopes = fresh_scopes;
        }
    }

    /// Clears all field-level and form-level errors before submitting.
    fn clear_errors(&mut self) {
        self.name_error = None;
        self.description_error = None;
        self.error = None;
    }

    /// Places a server error message beside the field it refers to.
    fn apply_server_error(&mut self, error: &ApiError) {
        self.clear_errors();
        let lower = error.message.to_ascii_lowercase();
        if lower.contains("app a name") || lower.contains("app name") {
            self.name_error = Some(error.message.clone());
        } else if lower.contains("description") {
            self.description_error = Some(error.message.clone());
        } else {
            self.error = Some(error.message.clone());
        }
    }
}

/// Inline form state for issuing a new bot token.
pub struct TokenForm {
    /// Unique identifier for this opened form instance so late answers never touch another.
    editor_id: u64,
    /// Token label input.
    pub name: TextEdit,
    /// Inline validation or server error for the label field.
    pub name_error: Option<String>,
    /// General server error, if any.
    pub error: Option<String>,
    /// Whether `apps.createToken` is in flight.
    pub busy: bool,
}

impl TokenForm {
    /// Creates an empty token creation form with `editor_id`.
    fn new(editor_id: u64) -> Self {
        Self { editor_id, name: TextEdit::default(), name_error: None, error: None, busy: false }
    }
}

/// Inline form state for creating an incoming webhook with a searchable server-backed channel picker.
pub struct WebhookForm {
    /// Unique identifier for this opened form instance so late answers never touch another.
    editor_id: u64,
    /// Webhook label input.
    pub name: TextEdit,
    /// Search text sent to `channels.browse`.
    pub channel_query: TextEdit,
    /// Selected target channel ID, if any.
    pub channel: Option<ChannelId>,
    /// Non-archived channels loaded from `channels.browse` for the active search.
    pub browsed_channels: Vec<Channel>,
    /// Pagination cursor for loading another page of `channels.browse` results, if more exist.
    pub channels_next: Option<String>,
    /// Whether the first page of `channels.browse` for the active search is in flight.
    pub loading_channels: bool,
    /// Whether a follow-up page of `channels.browse` is in flight.
    pub loading_more_channels: bool,
    /// Error from the latest failed `channels.browse` call, if any.
    pub channels_load_error: Option<String>,
    /// Inline validation or server error for the webhook label field.
    pub name_error: Option<String>,
    /// Inline validation or server error for the target channel picker.
    pub channel_error: Option<String>,
    /// General server error, if any.
    pub error: Option<String>,
    /// Whether `apps.createWebhook` is in flight.
    pub busy: bool,
    /// Generation ID matching the active `channels.browse` search.
    browse_request: u64,
}

impl WebhookForm {
    /// Creates an empty webhook form with `editor_id` and initial `browse_request`.
    fn new(editor_id: u64, browse_request: u64) -> Self {
        Self {
            editor_id,
            name: TextEdit::default(),
            channel_query: TextEdit::default(),
            channel: None,
            browsed_channels: Vec::new(),
            channels_next: None,
            loading_channels: true,
            loading_more_channels: false,
            channels_load_error: None,
            name_error: None,
            channel_error: None,
            error: None,
            busy: false,
            browse_request,
        }
    }

    /// Places a server error message beside the field it refers to.
    fn apply_server_error(&mut self, error: &ApiError) {
        self.name_error = None;
        self.channel_error = None;
        self.error = None;
        let lower = error.message.to_ascii_lowercase();
        if lower.contains("webhook a name") || lower.contains("webhook name") {
            self.name_error = Some(error.message.clone());
        } else if lower.contains("channel") || lower.contains("join") || lower.contains("archived") {
            self.channel_error = Some(error.message.clone());
        } else {
            self.error = Some(error.message.clone());
        }
    }
}

/// Detail screen state for one workspace app, owning its tokens, webhooks, and one-time secrets.
pub struct AppDetail {
    /// Callback settings for the current tab visit.
    commands: commands::Settings,
    /// Unique identifier for this opened detail instance so late answers never touch another app.
    editor_id: u64,
    /// App currently being managed.
    pub app_id: BotAppId,
    /// Active tab for this app.
    pub tab: DetailTab,
    /// Active tokens for this app, newest first.
    pub tokens: Vec<BotTokenInfo>,
    /// Whether `apps.listTokens` has loaded cleanly.
    pub tokens_loaded: bool,
    /// Whether `apps.listTokens` is currently in flight.
    pub tokens_loading: bool,
    /// Error from the latest failed `apps.listTokens` call.
    pub tokens_error: Option<String>,
    /// Generation ID matching the active `apps.listTokens` request.
    tokens_request: u64,
    /// Open inline form for creating a bot token, if any.
    pub creating_token: Option<TokenForm>,
    /// Newly created bot token shown once, cleared on dismiss/tab switch/close/workspace change/sign out.
    pub revealed_token: Option<RevealedToken>,
    /// Active incoming webhooks for this app, newest first.
    pub webhooks: Vec<WebhookInfo>,
    /// Whether `apps.listWebhooks` has loaded cleanly.
    pub webhooks_loaded: bool,
    /// Whether `apps.listWebhooks` is currently in flight.
    pub webhooks_loading: bool,
    /// Error from the latest failed `apps.listWebhooks` call.
    pub webhooks_error: Option<String>,
    /// Generation ID matching the active `apps.listWebhooks` request.
    webhooks_request: u64,
    /// Monotonic counter bumped whenever switching tabs, so an in-flight webhook rotation started
    /// before leaving the Webhooks tab cannot restore a secret after the tab is left.
    webhooks_tab_epoch: u64,
    /// In-flight `apps.rotateWebhook` calls keyed by webhook ID, allowing one rotation at a time
    /// per webhook and dropping stale replies.
    rotating_webhooks: HashMap<WebhookId, u64>,
    /// Highest rotation request ID started in this detail view so an older rotation finishing
    /// later never overwrites a newer revealed webhook URL.
    last_rotation_id: u64,
    /// Open inline form for creating an incoming webhook, if any.
    pub creating_webhook: Option<WebhookForm>,
    /// Newly created or rotated webhook URL shown once, cleared on dismiss/tab switch/close/workspace change/sign out.
    pub revealed_webhook: Option<RevealedWebhook>,
}

impl AppDetail {
    /// Builds a fresh detail state for `app_id` starting on `tab`.
    fn new(editor_id: u64, app_id: BotAppId, tab: DetailTab) -> Self {
        Self {
            commands: Default::default(),
            editor_id,
            app_id,
            tab,
            tokens: Vec::new(),
            tokens_loaded: false,
            tokens_loading: false,
            tokens_error: None,
            tokens_request: 0,
            creating_token: None,
            revealed_token: None,
            webhooks: Vec::new(),
            webhooks_loaded: false,
            webhooks_loading: false,
            webhooks_error: None,
            webhooks_request: 0,
            webhooks_tab_epoch: 0,
            rotating_webhooks: HashMap::new(),
            last_rotation_id: 0,
            creating_webhook: None,
            revealed_webhook: None,
        }
    }

    /// Clears every one-time secret from memory.
    fn clear_secrets(&mut self) {
        self.revealed_token = None;
        self.revealed_webhook = None;
        self.commands.secret = None;
    }
}

/// Identifies one editable text field inside [`AppForm`].
#[derive(Clone, Copy)]
enum AppFormField {
    /// App display name field.
    Name,
    /// App description field.
    Description,
}

/// Plain-English short name for a [`BotScope`].
#[must_use]
pub const fn scope_label(scope: BotScope) -> &'static str {
    match scope {
        BotScope::ChannelsRead => "Read channels",
        BotScope::MessagesRead => "Read messages",
        BotScope::MessagesWrite => "Post messages",
        BotScope::ReactionsWrite => "Add reactions",
        BotScope::PeopleRead => "Read people",
        BotScope::FilesRead => "Read files",
        BotScope::FilesWrite => "Upload files",
        BotScope::Commands => "Add slash commands",
        BotScope::Interactions => "Use buttons and dialogs",
    }
}

/// One plain sentence describing what `scope` allows a bot token to do.
#[must_use]
pub const fn scope_sentence(scope: BotScope) -> &'static str {
    match scope {
        BotScope::ChannelsRead => "Read public channels, joined private channels, channel members, and bookmarks.",
        BotScope::MessagesRead => "Read message history, threads, pins, and search results in accessible channels.",
        BotScope::MessagesWrite => "Post messages and edit or delete the bot's own messages in joined channels.",
        BotScope::ReactionsWrite => "Add and remove the bot's own emoji reactions in joined channels.",
        BotScope::PeopleRead => "Read workspace member profiles and presence.",
        BotScope::FilesRead => "List, search, and download files in accessible channels.",
        BotScope::FilesWrite => "Upload files and rename or delete the bot's own files.",
        BotScope::Commands => "Add slash commands to the workspace and receive them when people run them.",
        BotScope::Interactions => "Receive button presses and dialog answers, and open dialogs for the person who pressed.",
    }
}

/// Stable element key for the checkbox toggling `scope` in [`AppForm`].
#[must_use]
pub const fn scope_key(scope: BotScope) -> &'static str {
    match scope {
        BotScope::ChannelsRead => "app-scope-channels-read",
        BotScope::MessagesRead => "app-scope-messages-read",
        BotScope::MessagesWrite => "app-scope-messages-write",
        BotScope::ReactionsWrite => "app-scope-reactions-write",
        BotScope::PeopleRead => "app-scope-people-read",
        BotScope::FilesRead => "app-scope-files-read",
        BotScope::FilesWrite => "app-scope-files-write",
        BotScope::Commands => "app-scope-commands",
        BotScope::Interactions => "app-scope-interactions",
    }
}

/// Summarises a bot's scopes in plain words for list rows and headers.
#[must_use]
pub fn scopes_summary(scopes: &[BotScope]) -> String {
    if scopes.is_empty() {
        return "Webhooks only (no bot scopes)".to_owned();
    }
    scopes.iter().map(|&scope| scope_label(scope)).collect::<Vec<_>>().join(" · ")
}

/// Returns whether the current member may modify, toggle, or manage tokens/webhooks for `app`.
#[must_use]
pub fn can_manage_app(home: &Home, app: &BotApp) -> bool {
    home.store.can_manage_apps() && (home.store.me().role >= Role::Admin || app.created_by == home.store.me().id)
}

impl App {
    /// Opens the "Apps" management dialog on the searchable apps list and reloads apps from the server.
    pub fn open_apps(&mut self, tx: &mut Tx) {
        self.open_apps_from(Some("workspace".to_owned()), tx);
    }

    /// Opens the "Apps" management dialog, recording `return_focus` to restore on close.
    pub fn open_apps_from(&mut self, return_focus: Option<String>, tx: &mut Tx) {
        self.workspace_menu = false;
        self.profile.close_hover_card();
        self.profile.close_self_menu();
        let can_manage = {
            let Some(home) = &mut self.home else { return };
            home.message_menu = None;
            home.emoji_picker = None;
            home.attach.drop_hover = None;
            home.groups.card = None;
            home.apps.clear_secrets();
            let can_manage = home.store.can_manage_apps();
            home.apps.forbidden = !can_manage;
            let mut query = TextEdit::default();
            query.focused = can_manage;
            home.apps.manager = Some(AppsManager { query, return_focus, mode: AppsMode::List });
            can_manage
        };
        if can_manage {
            tx.focus_when_shown("apps-search", false);
            self.load_apps_list();
        } else {
            tx.focus_when_shown("apps-close", false);
        }
    }

    /// Closes the "Apps" dialog, clearing any one-time secrets from memory, and restores focus.
    pub fn close_apps(&mut self, tx: &mut Tx) {
        let return_focus = {
            let Some(home) = &mut self.home else { return };
            home.apps.clear_secrets();
            home.apps.manager.take().and_then(|mgr| mgr.return_focus)
        };
        if let Some(key) = return_focus {
            tx.focus(key, false);
        } else {
            tx.focus("workspace", false);
        }
    }

    /// Handles Escape for the modal "Apps" dialog, closing one inner layer at a time and clearing
    /// any shown secrets before stepping back.
    ///
    /// Returns `true` when the Apps dialog consumed Escape.
    pub(crate) fn close_apps_top(&mut self, tx: &mut Tx) -> bool {
        let has_manager = self.home.as_ref().is_some_and(|home| home.apps.manager.is_some());
        if !has_manager {
            return false;
        }
        if self.close_apps_inner_layer(tx) {
            return true;
        }
        self.close_apps(tx);
        true
    }

    /// Steps back one sub-layer inside [`AppsManager`] without closing the outer dialog.
    ///
    /// Order: webhook form -> revealed secret -> token form -> create/edit form -> app detail.
    /// Returns `true` when an inner layer closed.
    pub(crate) fn close_apps_inner_layer(&mut self, tx: &mut Tx) -> bool {
        let Some(home) = &mut self.home else { return false };
        let Some(manager) = &mut home.apps.manager else { return false };
        match &mut manager.mode {
            AppsMode::List => false,
            AppsMode::Form(form) => {
                let return_detail = form.return_to_detail;
                match return_detail {
                    Some(app_id) => {
                        self.open_app_detail(app_id, DetailTab::Tokens, tx);
                    }
                    None => {
                        manager.mode = AppsMode::List;
                        tx.focus_when_shown("apps-search", false);
                    }
                }
                true
            }
            AppsMode::Detail(detail) => {
                if detail.commands.secret.take().is_some() || detail.commands.form.take().is_some() {
                    detail.commands.error = None;
                    tx.focus_when_shown("app-tab-commands", false);
                    return true;
                }
                if detail.creating_webhook.take().is_some() {
                    tx.focus_when_shown("app-webhooks-new", false);
                    return true;
                }
                if detail.revealed_token.take().is_some() {
                    tx.focus_when_shown("app-tokens-new", false);
                    return true;
                }
                if detail.revealed_webhook.take().is_some() {
                    tx.focus_when_shown("app-webhooks-new", false);
                    return true;
                }
                if detail.creating_token.take().is_some() {
                    tx.focus_when_shown("app-tokens-new", false);
                    return true;
                }
                detail.clear_secrets();
                manager.mode = AppsMode::List;
                tx.focus_when_shown("apps-search", false);
                true
            }
        }
    }

    /// Reacts to gateway events that can reflect another admin changing apps or workspace
    /// permissions, reloading the list silently when the dialog is open.
    pub(crate) fn on_apps_workspace_event(&mut self) {
        let should_reload = {
            let Some(home) = &mut self.home else { return };
            if home.apps.manager.is_none() {
                return;
            }
            if !home.store.can_manage_apps() {
                home.apps.clear_secrets();
                home.apps.forbidden = true;
                home.apps.loading = false;
                if let Some(manager) = &mut home.apps.manager {
                    manager.mode = AppsMode::List;
                }
                return;
            }
            home.apps.forbidden = false;
            true
        };
        if should_reload {
            self.load_apps_list();
        }
    }

    /// Requests `apps.list { include_disabled: true }` and ignores stale answers.
    pub fn load_apps_list(&mut self) {
        let request = {
            let Some(home) = &mut self.home else { return };
            if !home.store.can_manage_apps() {
                home.apps.forbidden = true;
                home.apps.loading = false;
                return;
            }
            let request = home.apps.alloc_id();
            home.apps.list_request = request;
            home.apps.loading = true;
            home.apps.error = None;
            home.apps.forbidden = false;
            request
        };
        crate::actions::apps::dispatch_list(self, true, move |app, answer| {
            app.apply_apps_list(request, answer);
        });
    }

    /// Applies an `apps.list` answer when its `request` ID is still the newest.
    fn apply_apps_list(&mut self, request: u64, answer: Result<ListOutput, ApiError>) {
        let Some(home) = &mut self.home else { return };
        if home.apps.list_request != request {
            return;
        }
        home.apps.loading = false;
        match answer {
            Ok(output) => {
                home.apps.apps = output.apps;
                home.apps.loaded = true;
                home.apps.error = None;
                home.apps.forbidden = false;
                // Propagate fresh server fields (such as scope changes by another admin) into an
                // open edit form for any fields the person has not locally edited yet.
                if let Some(manager) = &mut home.apps.manager
                    && let AppsMode::Form(form) = &mut manager.mode
                    && let Some(app_id) = form.editing
                    && let Some(fresh) = home.apps.apps.iter().find(|a| a.id == app_id)
                {
                    form.sync_from_server(fresh);
                }
            }
            Err(error) if error.code == ErrorCode::Forbidden => {
                home.apps.clear_secrets();
                home.apps.forbidden = true;
                home.apps.error = Some(error.message);
                if let Some(manager) = &mut home.apps.manager {
                    manager.mode = AppsMode::List;
                }
            }
            Err(error) => {
                home.apps.error = Some(error.message);
            }
        }
    }

    /// Switches the Apps dialog to the Create App form.
    pub fn open_create_app(&mut self, tx: &mut Tx) {
        let Some(home) = &mut self.home else { return };
        if !home.store.can_manage_apps() {
            return;
        }
        home.apps.clear_secrets();
        let editor_id = home.apps.alloc_id();
        let form = AppForm::new(editor_id, None, None, "", "", Vec::new());
        let manager =
            home.apps.manager.get_or_insert_with(|| AppsManager { query: TextEdit::default(), return_focus: None, mode: AppsMode::List });
        manager.mode = AppsMode::Form(Box::new(form));
        tx.focus_when_shown("app-form-name", false);
    }

    /// Switches the Apps dialog to the Edit App form for `app_id` and reloads the latest app
    /// metadata and scopes from the server.
    pub fn open_edit_app(&mut self, app_id: BotAppId, return_to_detail: Option<BotAppId>, tx: &mut Tx) {
        {
            let Some(home) = &mut self.home else { return };
            let Some(app) = home.apps.apps.iter().find(|a| a.id == app_id).cloned() else { return };
            if !can_manage_app(home, &app) {
                return;
            }
            home.apps.clear_secrets();
            let editor_id = home.apps.alloc_id();
            let form = AppForm::new(editor_id, Some(app.id), return_to_detail, &app.name, &app.description, app.scopes);
            let manager = home.apps.manager.get_or_insert_with(|| AppsManager {
                query: TextEdit::default(),
                return_focus: None,
                mode: AppsMode::List,
            });
            manager.mode = AppsMode::Form(Box::new(form));
        }
        tx.focus_when_shown("app-form-name", false);
        self.load_apps_list();
    }

    /// Opens the detail screen for `app_id` on `tab`, clearing any previous secrets and loading
    /// the latest app metadata, tokens, and webhooks from the server.
    pub fn open_app_detail(&mut self, app_id: BotAppId, tab: DetailTab, tx: &mut Tx) {
        if !self.show_app_detail(app_id, tab) {
            return;
        }
        let focus_target = match tab {
            DetailTab::Tokens => "app-tab-tokens",
            DetailTab::Webhooks => "app-tab-webhooks",
            DetailTab::Commands => "app-tab-commands",
        };
        tx.focus_when_shown(focus_target, false);
    }

    /// Opens the same authorized detail screen for window actions and pointer presses.
    pub(crate) fn show_app_detail(&mut self, app_id: BotAppId, tab: DetailTab) -> bool {
        let (tokens_req, webhooks_req) = {
            let Some(home) = &mut self.home else { return false };
            let Some(app) = home.apps.apps.iter().find(|a| a.id == app_id) else { return false };
            if !can_manage_app(home, app) {
                return false;
            }
            home.apps.clear_secrets();
            let editor_id = home.apps.alloc_id();
            let tokens_req = home.apps.alloc_id();
            let webhooks_req = home.apps.alloc_id();
            let mut detail = AppDetail::new(editor_id, app_id, tab);
            detail.tokens_loading = true;
            detail.tokens_request = tokens_req;
            detail.webhooks_loading = true;
            detail.webhooks_request = webhooks_req;
            let manager = home.apps.manager.get_or_insert_with(|| AppsManager {
                query: TextEdit::default(),
                return_focus: None,
                mode: AppsMode::List,
            });
            manager.mode = AppsMode::Detail(Box::new(detail));
            (tokens_req, webhooks_req)
        };
        self.load_apps_list();
        self.fetch_app_tokens(app_id, tokens_req);
        self.fetch_app_webhooks(app_id, webhooks_req);
        if tab == DetailTab::Commands {
            self.load_app_commands();
        }
        true
    }

    /// Switches tabs in [`AppDetail`], clearing any shown secret and
    /// invalidating in-flight webhook rotation reveals started on the previous tab visit.
    pub fn select_app_detail_tab(&mut self, tab: DetailTab) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
            && detail.tab != tab
        {
            detail.clear_secrets();
            detail.creating_token = None;
            detail.creating_webhook = None;
            detail.webhooks_tab_epoch = detail.webhooks_tab_epoch.wrapping_add(1);
            detail.tab = tab;
            detail.commands = Default::default();
            if tab == DetailTab::Commands {
                self.load_app_commands();
            }
        }
    }

    /// Returns from any sub-view back to the searchable apps list, clearing any shown secret.
    pub fn back_to_apps_list(&mut self, tx: &mut Tx) {
        if let Some(home) = &mut self.home {
            home.apps.clear_secrets();
            if let Some(manager) = &mut home.apps.manager {
                manager.mode = AppsMode::List;
                tx.focus_when_shown("apps-search", false);
            }
        }
    }

    /// Validates and submits the open create/edit [`AppForm`].
    pub fn submit_app_form(&mut self) {
        enum Call {
            Create(Create),
            Update(Update),
        }
        let (editor_id, return_to_detail, call) = {
            let Some(home) = &mut self.home else { return };
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Form(form) = &mut manager.mode else { return };
            if form.busy {
                return;
            }
            form.clear_errors();
            let name = match check_name(&form.name.text) {
                Ok(name) => Some(name),
                Err(error) => {
                    form.name_error = Some(error.message);
                    None
                }
            };
            let description = match check_description(&form.description.text) {
                Ok(desc) => Some(desc),
                Err(error) => {
                    form.description_error = Some(error.message);
                    None
                }
            };
            let (Some(name), Some(description)) = (name, description) else { return };
            form.busy = true;
            let editor_id = form.editor_id;
            let return_to_detail = form.return_to_detail;
            let scopes = normalize_scopes(&form.scopes);
            let call = match form.editing {
                None => Call::Create(Create { name, description, scopes }),
                // Send only the fields that changed from this editor's baseline so editing a
                // description never restores scopes another admin removed in the meantime.
                Some(app) => Call::Update(Update {
                    app,
                    name: (name != form.initial_name).then_some(name),
                    description: (description != form.initial_description).then_some(description),
                    scopes: (scopes != form.initial_scopes).then_some(scopes),
                }),
            };
            (editor_id, return_to_detail, call)
        };

        match call {
            Call::Create(req) => {
                crate::actions::apps::dispatch_create(self, req, move |app, answer| {
                    app.finish_app_form(editor_id, true, return_to_detail, answer);
                });
            }
            Call::Update(req) => {
                crate::actions::apps::dispatch_update(self, req, move |app, answer| {
                    app.finish_app_form(editor_id, false, return_to_detail, answer);
                });
            }
        }
    }

    /// Handles the server answer for `apps.create` or `apps.update`, touching the open form only
    /// when its `editor_id` still matches.
    fn finish_app_form(&mut self, editor_id: u64, created: bool, return_to_detail: Option<BotAppId>, answer: Result<BotApp, ApiError>) {
        match answer {
            Ok(bot_app) => {
                let app_id = bot_app.id;
                let name = bot_app.name.clone();
                let still_this_form = {
                    let Some(home) = &mut self.home else { return };
                    home.apps.upsert_app(bot_app);
                    home.apps.loaded = true;
                    home.apps.manager.as_ref().is_some_and(|m| matches!(&m.mode, AppsMode::Form(form) if form.editor_id == editor_id))
                };
                if still_this_form {
                    if created || return_to_detail == Some(app_id) {
                        // Open the app detail screen directly so newly created apps can mint
                        // tokens or webhooks right away.
                        let (tokens_req, webhooks_req) = {
                            let Some(home) = &mut self.home else { return };
                            let detail_id = home.apps.alloc_id();
                            let tokens_req = home.apps.alloc_id();
                            let webhooks_req = home.apps.alloc_id();
                            let mut detail = AppDetail::new(detail_id, app_id, DetailTab::Tokens);
                            detail.tokens_loading = true;
                            detail.tokens_request = tokens_req;
                            detail.webhooks_loading = true;
                            detail.webhooks_request = webhooks_req;
                            if let Some(manager) = &mut home.apps.manager {
                                manager.mode = AppsMode::Detail(Box::new(detail));
                            }
                            (tokens_req, webhooks_req)
                        };
                        self.fetch_app_tokens(app_id, tokens_req);
                        self.fetch_app_webhooks(app_id, webhooks_req);
                    } else if let Some(home) = &mut self.home
                        && let Some(manager) = &mut home.apps.manager
                    {
                        manager.mode = AppsMode::List;
                    }
                }
                let notice = if created { format!("Created {name}.") } else { format!("Saved {name}.") };
                self.toast(notice);
                self.changed();
            }
            Err(error) => {
                if let Some(home) = &mut self.home
                    && let Some(manager) = &mut home.apps.manager
                    && let AppsMode::Form(form) = &mut manager.mode
                    && form.editor_id == editor_id
                {
                    form.busy = false;
                    form.apply_server_error(&error);
                }
            }
        }
    }

    /// Opens a confirmation dialog before turning `app_id` off or on, stating clearly what stops or
    /// resumes working.
    pub fn ask_set_app_enabled(&mut self, app_id: BotAppId, enabled: bool) {
        let name = {
            let Some(home) = &self.home else { return };
            let Some(app) = home.apps.apps.iter().find(|a| a.id == app_id) else { return };
            if !can_manage_app(home, app) {
                return;
            }
            app.name.clone()
        };
        let (title, body, verb) = if enabled {
            (
                format!("Turn on {name}?"),
                "Its bot will become active again, and its non-revoked tokens and incoming webhooks will start working.".to_owned(),
                "Turn on",
            )
        } else {
            (
                format!("Turn off {name}?"),
                "Its bot will be deactivated, all of its tokens and incoming webhooks will stop working right away, and open bot connections will close."
                    .to_owned(),
                "Turn off",
            )
        };
        self.confirm = Some(Confirm::new(title, body, verb, move |s: &mut App| {
            s.set_app_enabled(app_id, enabled);
        }));
    }

    /// Calls `apps.setEnabled` for `app_id` and updates the cached app state on completion.
    fn set_app_enabled(&mut self, app_id: BotAppId, enabled: bool) {
        crate::actions::apps::dispatch_set_enabled(self, app_id, enabled, move |app, answer| match answer {
            Ok(updated) => {
                let name = updated.name.clone();
                if let Some(home) = &mut app.home
                    && !enabled
                    && let Some(manager) = &mut home.apps.manager
                    && let AppsMode::Detail(detail) = &mut manager.mode
                    && detail.app_id == app_id
                {
                    detail.creating_token = None;
                    detail.creating_webhook = None;
                }
                let notice = if enabled { format!("Turned on {name}.") } else { format!("Turned off {name}.") };
                app.toast(notice);
                app.changed();
            }
            Err(error) => app.toast_error(error.message),
        });
    }

    // Tokens

    /// Fetches active tokens for `app_id` via `apps.listTokens`.
    fn fetch_app_tokens(&mut self, app_id: BotAppId, request: u64) {
        crate::actions::apps::dispatch_list_tokens(self, app_id, false, move |app, answer| {
            app.apply_app_tokens(app_id, request, answer);
        });
    }

    /// Retries loading tokens for the open [`AppDetail`].
    pub fn retry_app_tokens(&mut self) {
        let (app_id, request) = {
            let Some(home) = &mut self.home else { return };
            let request = home.apps.alloc_id();
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            detail.tokens_request = request;
            detail.tokens_loading = true;
            detail.tokens_error = None;
            (detail.app_id, request)
        };
        self.fetch_app_tokens(app_id, request);
    }

    /// Applies an `apps.listTokens` response when the matching detail view and request ID are still open.
    fn apply_app_tokens(&mut self, app_id: BotAppId, request: u64, answer: Result<TokenList, ApiError>) {
        let Some(home) = &mut self.home else { return };
        let Some(manager) = &mut home.apps.manager else { return };
        let AppsMode::Detail(detail) = &mut manager.mode else { return };
        if detail.app_id != app_id || detail.tokens_request != request {
            return;
        }
        detail.tokens_loading = false;
        match answer {
            Ok(list) => {
                detail.tokens = list.tokens;
                detail.tokens_loaded = true;
                detail.tokens_error = None;
            }
            Err(error) => detail.tokens_error = Some(error.message),
        }
    }

    /// Opens the inline New Token form inside [`AppDetail`].
    pub fn open_create_token(&mut self, tx: &mut Tx) {
        let Some(home) = &mut self.home else { return };
        let enabled = home
            .apps
            .manager
            .as_ref()
            .and_then(|m| match &m.mode {
                AppsMode::Detail(d) => Some(d.app_id),
                _ => None,
            })
            .and_then(|id| home.apps.apps.iter().find(|a| a.id == id))
            .is_some_and(|a| a.enabled && can_manage_app(home, a));
        if !enabled {
            return;
        }
        let editor_id = home.apps.alloc_id();
        if let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
        {
            detail.revealed_token = None;
            detail.creating_token = Some(TokenForm::new(editor_id));
            tx.focus_when_shown("app-token-name", false);
        }
    }

    /// Cancels the inline New Token form inside [`AppDetail`].
    pub fn cancel_create_token(&mut self, tx: &mut Tx) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
        {
            detail.creating_token = None;
            tx.focus_when_shown("app-tokens-new", false);
        }
    }

    /// Validates and submits the inline New Token form via `apps.createToken`.
    pub fn submit_create_token(&mut self) {
        let (detail_id, form_id, app_id, name) = {
            let Some(home) = &mut self.home else { return };
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            let Some(form) = &mut detail.creating_token else { return };
            if form.busy {
                return;
            }
            form.name_error = None;
            form.error = None;
            let name = match check_label(&form.name.text, "token") {
                Ok(name) => name,
                Err(error) => {
                    form.name_error = Some(error.message);
                    return;
                }
            };
            form.busy = true;
            (detail.editor_id, form.editor_id, detail.app_id, name)
        };
        self.backend.call(CreateToken { app: app_id, name }, move |app, answer| {
            app.finish_create_token(detail_id, form_id, answer);
        });
    }

    /// Handles `apps.createToken`, revealing the secret once only when the same detail and token
    /// form are still open, and invalidates any older pending `apps.listTokens` fetch.
    fn finish_create_token(&mut self, detail_id: u64, form_id: u64, answer: Result<CreatedBotToken, ApiError>) {
        let refetch = {
            let Some(home) = &mut self.home else { return };
            let next_req = home.apps.alloc_id();
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            if detail.editor_id != detail_id {
                return;
            }
            match answer {
                Ok(created) => {
                    if detail.tokens.iter().all(|t| t.id != created.info.id) {
                        detail.tokens.insert(0, created.info.clone());
                    }
                    let matches_form = detail.creating_token.as_ref().is_some_and(|f| f.editor_id == form_id);
                    if matches_form {
                        detail.creating_token = None;
                        detail.revealed_token = Some(RevealedToken { info: created.info, token: created.token });
                    }
                    // Invalidate any in-flight `apps.listTokens` that predates this creation, and
                    // replace it with a fresh fetch if the list was still loading.
                    let needs_refetch = detail.tokens_loading || !detail.tokens_loaded;
                    detail.tokens_request = next_req;
                    if needs_refetch {
                        detail.tokens_loading = true;
                        detail.tokens_error = None;
                        Some((detail.app_id, next_req))
                    } else {
                        None
                    }
                }
                Err(error) => {
                    if let Some(form) = detail.creating_token.as_mut().filter(|f| f.editor_id == form_id) {
                        form.busy = false;
                        let lower = error.message.to_ascii_lowercase();
                        if lower.contains("token a name") || lower.contains("token name") {
                            form.name_error = Some(error.message);
                        } else {
                            form.error = Some(error.message);
                        }
                    }
                    None
                }
            }
        };
        if let Some((app_id, request)) = refetch {
            self.fetch_app_tokens(app_id, request);
        }
    }

    /// Copies the currently revealed bot token secret to the clipboard without putting it in any toast.
    pub fn copy_revealed_token(&mut self, tx: &mut Tx) {
        let token = self.home.as_ref().and_then(|home| match &home.apps.manager.as_ref()?.mode {
            AppsMode::Detail(detail) => detail.revealed_token.as_ref().map(|r| r.token.expose().to_owned()),
            _ => None,
        });
        if let Some(secret) = token {
            tx.copy(&secret);
            self.toast("Token copied.");
        }
    }

    /// Dismisses the one-time revealed bot token and clears its secret from memory immediately.
    pub fn dismiss_revealed_token(&mut self, tx: &mut Tx) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
        {
            detail.revealed_token = None;
            tx.focus_when_shown("app-tokens-new", false);
        }
    }

    /// Asks for confirmation before revoking a bot token.
    pub fn ask_revoke_token(&mut self, token_id: BotTokenId, name: String) {
        self.confirm = Some(Confirm::new(
            format!("Revoke token “{name}”?"),
            "Any integration using this token will lose access right away and open connections will close. This can't be undone.",
            "Revoke token",
            move |s: &mut App| s.revoke_token(token_id, name.clone()),
        ));
    }

    /// Calls `apps.revokeToken`, removes the token from the open detail view, and invalidates any
    /// older pending `apps.listTokens` fetch.
    fn revoke_token(&mut self, token_id: BotTokenId, name: String) {
        crate::actions::apps::dispatch_revoke_token(self, token_id, move |app, answer| match answer {
            Ok(_) => {
                let refetch = if let Some(home) = &mut app.home {
                    let next_req = home.apps.alloc_id();
                    if let Some(manager) = &mut home.apps.manager
                        && let AppsMode::Detail(detail) = &mut manager.mode
                    {
                        detail.tokens.retain(|t| t.id != token_id);
                        if detail.revealed_token.as_ref().is_some_and(|r| r.info.id == token_id) {
                            detail.revealed_token = None;
                        }
                        let needs_refetch = detail.tokens_loading || !detail.tokens_loaded;
                        detail.tokens_request = next_req;
                        if needs_refetch {
                            detail.tokens_loading = true;
                            detail.tokens_error = None;
                            Some((detail.app_id, next_req))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((app_id, request)) = refetch {
                    app.fetch_app_tokens(app_id, request);
                }
                app.toast(format!("Revoked token “{name}”."));
            }
            Err(error) => app.toast_error(error.message),
        });
    }

    // Webhooks

    /// Builds the current server origin (`https://host`) for assembling full incoming webhook URLs.
    fn server_origin(&self) -> String {
        let raw = self
            .backend
            .api()
            .map(|api| api.server().as_str())
            .or_else(|| self.saved.last_server.as_ref().map(url::Url::as_str))
            .unwrap_or("https://your-server");
        raw.trim_end_matches('/').to_owned()
    }

    /// Wraps a newly created or rotated webhook's full URL in [`Secret`].
    fn revealed_webhook(&self, created: CreatedWebhook, rotated: bool) -> RevealedWebhook {
        let origin = self.server_origin();
        let url = Secret::new(format!("{origin}/hooks/{}/{}", created.info.id, created.secret.expose()));
        RevealedWebhook { info: created.info, url, rotated }
    }

    /// Fetches active incoming webhooks for `app_id` via `apps.listWebhooks`.
    fn fetch_app_webhooks(&mut self, app_id: BotAppId, request: u64) {
        crate::actions::apps::dispatch_list_webhooks(self, app_id, false, move |app, answer| {
            app.apply_app_webhooks(app_id, request, answer);
        });
    }

    /// Retries loading incoming webhooks for the open [`AppDetail`].
    pub fn retry_app_webhooks(&mut self) {
        let (app_id, request) = {
            let Some(home) = &mut self.home else { return };
            let request = home.apps.alloc_id();
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            detail.webhooks_request = request;
            detail.webhooks_loading = true;
            detail.webhooks_error = None;
            (detail.app_id, request)
        };
        self.fetch_app_webhooks(app_id, request);
    }

    /// Applies an `apps.listWebhooks` response and resolves any unjoined target channel names.
    fn apply_app_webhooks(&mut self, app_id: BotAppId, request: u64, answer: Result<WebhookList, ApiError>) {
        let channel_ids = {
            let Some(home) = &mut self.home else { return };
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            if detail.app_id != app_id || detail.webhooks_request != request {
                return;
            }
            detail.webhooks_loading = false;
            match answer {
                Ok(list) => {
                    let ids: Vec<ChannelId> = list.webhooks.iter().map(|w| w.channel).collect();
                    detail.webhooks = list.webhooks;
                    detail.webhooks_loaded = true;
                    detail.webhooks_error = None;
                    ids
                }
                Err(error) => {
                    detail.webhooks_error = Some(error.message);
                    Vec::new()
                }
            }
        };
        if !channel_ids.is_empty() {
            self.ensure_webhook_channel_names(&channel_ids);
        }
    }

    /// Opens the inline New Webhook form inside [`AppDetail`] and fetches selectable channels from
    /// `channels.browse`.
    pub fn open_create_webhook(&mut self, tx: &mut Tx) {
        let browse_request = {
            let Some(home) = &mut self.home else { return };
            let enabled = home
                .apps
                .manager
                .as_ref()
                .and_then(|m| match &m.mode {
                    AppsMode::Detail(d) => Some(d.app_id),
                    _ => None,
                })
                .and_then(|id| home.apps.apps.iter().find(|a| a.id == id))
                .is_some_and(|a| a.enabled && can_manage_app(home, a));
            if !enabled {
                return;
            }
            let editor_id = home.apps.alloc_id();
            let browse_request = home.apps.alloc_id();
            if let Some(manager) = &mut home.apps.manager
                && let AppsMode::Detail(detail) = &mut manager.mode
            {
                detail.revealed_webhook = None;
                detail.creating_webhook = Some(WebhookForm::new(editor_id, browse_request));
            } else {
                return;
            }
            browse_request
        };
        tx.focus_when_shown("app-webhook-name", false);
        self.fetch_webhook_channels(browse_request, String::new(), None);
    }

    /// Cancels the inline New Webhook form inside [`AppDetail`].
    pub fn cancel_create_webhook(&mut self, tx: &mut Tx) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
        {
            detail.creating_webhook = None;
            tx.focus_when_shown("app-webhooks-new", false);
        }
    }

    /// Sends the webhook channel picker's search query to `channels.browse`.
    pub fn search_webhook_channels(&mut self) {
        let (browse_request, query) = {
            let Some(home) = &mut self.home else { return };
            let browse_request = home.apps.alloc_id();
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            let Some(form) = &mut detail.creating_webhook else { return };
            form.channel_error = None;
            form.error = None;
            form.browse_request = browse_request;
            form.loading_channels = true;
            form.loading_more_channels = false;
            form.channels_next = None;
            form.channels_load_error = None;
            (browse_request, form.channel_query.text.trim().to_owned())
        };
        self.fetch_webhook_channels(browse_request, query, None);
    }

    /// Loads the next page of `channels.browse` results for the open [`WebhookForm`].
    pub fn more_webhook_channels(&mut self) {
        let (browse_request, query, after) = {
            let Some(home) = &mut self.home else { return };
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            let Some(form) = &mut detail.creating_webhook else { return };
            if form.loading_channels || form.loading_more_channels {
                return;
            }
            let Some(after) = form.channels_next.clone() else { return };
            form.loading_more_channels = true;
            form.channels_load_error = None;
            (form.browse_request, form.channel_query.text.trim().to_owned(), after)
        };
        self.fetch_webhook_channels(browse_request, query, Some(after));
    }

    /// Fetches one page of eligible channels via `channels.browse`.
    ///
    /// Admins may add webhooks to any active public channel or joined private channel
    /// (`BrowseFilter::All`); non-admin members may only target channels they have joined
    /// (`BrowseFilter::Mine`).
    fn fetch_webhook_channels(&mut self, browse_request: u64, query: String, after: Option<String>) {
        let filter =
            if self.home.as_ref().is_some_and(|home| home.store.me().role >= Role::Admin) { BrowseFilter::All } else { BrowseFilter::Mine };
        let append = after.is_some();
        crate::actions::channels::dispatch_browse(self, Browse { query, after, include_archived: false, filter }, move |app, answer| {
            app.apply_webhook_channels(browse_request, append, answer);
        });
    }

    /// Folds a `channels.browse` response into [`WebhookForm`] and the shared channel-name cache.
    fn apply_webhook_channels(&mut self, browse_request: u64, append: bool, answer: Result<BrowseOutput, ApiError>) {
        let Some(home) = &mut self.home else { return };
        if let Ok(output) = &answer {
            for entry in &output.channels {
                home.apps.channel_names.insert(entry.channel.id, entry.channel.name.clone());
            }
        }
        let Some(manager) = &mut home.apps.manager else { return };
        let AppsMode::Detail(detail) = &mut manager.mode else { return };
        let Some(form) = &mut detail.creating_webhook else { return };
        if form.browse_request != browse_request {
            return;
        }
        if append {
            form.loading_more_channels = false;
        } else {
            form.loading_channels = false;
        }
        match answer {
            Ok(output) => {
                let page: Vec<Channel> =
                    output.channels.into_iter().map(|e| e.channel).filter(|c| !c.kind.is_direct() && !c.archived).collect();
                if append {
                    for channel in page {
                        if form.browsed_channels.iter().all(|known| known.id != channel.id) {
                            form.browsed_channels.push(channel);
                        }
                    }
                } else {
                    form.browsed_channels = page;
                }
                form.channels_next = output.next;
                form.channels_load_error = None;
            }
            Err(error) => {
                form.channels_load_error = Some(error.message);
            }
        }
    }

    /// Fetches names via `channels.browse` for any webhook channel IDs not yet in [`Home::store`]
    /// or [`AppsState::channel_names`].
    fn ensure_webhook_channel_names(&mut self, channel_ids: &[ChannelId]) {
        let (request, missing) = {
            let Some(home) = &mut self.home else { return };
            let missing: HashSet<ChannelId> =
                channel_ids.iter().copied().filter(|&cid| resolve_channel_name(home, cid).is_none()).collect();
            if missing.is_empty() {
                return;
            }
            let request = home.apps.alloc_id();
            home.apps.channel_lookup_request = request;
            (request, missing)
        };
        self.fetch_missing_webhook_channel_names(missing, request, None);
    }

    /// Walks pages of `channels.browse` until every ID in `missing` is resolved or no pages remain.
    fn fetch_missing_webhook_channel_names(&mut self, mut missing: HashSet<ChannelId>, request: u64, after: Option<String>) {
        crate::actions::channels::dispatch_browse(self, Browse { after, ..Browse::default() }, move |app, answer| {
            let next = {
                let Some(home) = &mut app.home else { return };
                let Ok(output) = answer else { return };
                for entry in output.channels {
                    missing.remove(&entry.channel.id);
                    home.apps.channel_names.insert(entry.channel.id, entry.channel.name);
                }
                if home.apps.channel_lookup_request != request || missing.is_empty() { None } else { output.next }
            };
            if let Some(after) = next {
                app.fetch_missing_webhook_channel_names(missing, request, Some(after));
            }
        });
    }

    /// Validates and submits the open [`WebhookForm`] via `apps.createWebhook`.
    pub fn submit_create_webhook(&mut self) {
        let (detail_id, form_id, app_id, channel, name) = {
            let Some(home) = &mut self.home else { return };
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            let Some(form) = &mut detail.creating_webhook else { return };
            if form.busy {
                return;
            }
            form.name_error = None;
            form.channel_error = None;
            form.error = None;
            let name = match check_label(&form.name.text, "webhook") {
                Ok(name) => Some(name),
                Err(error) => {
                    form.name_error = Some(error.message);
                    None
                }
            };
            if form.channel.is_none() {
                form.channel_error = Some("Choose a channel for this webhook to post in.".into());
            }
            let (Some(name), Some(channel)) = (name, form.channel) else { return };
            form.busy = true;
            (detail.editor_id, form.editor_id, detail.app_id, channel, name)
        };
        self.backend.call(CreateWebhook { app: app_id, channel, name }, move |app, answer| {
            app.finish_create_webhook(detail_id, form_id, answer);
        });
    }

    /// Handles `apps.createWebhook`, revealing the one-time URL only when the same detail and form
    /// are still open, and invalidates any older pending `apps.listWebhooks` fetch.
    fn finish_create_webhook(&mut self, detail_id: u64, form_id: u64, answer: Result<CreatedWebhook, ApiError>) {
        match answer {
            Ok(created) => {
                let channel = created.info.channel;
                let revealed = self.revealed_webhook(created, false);
                let refetch = {
                    let Some(home) = &mut self.home else { return };
                    let next_req = home.apps.alloc_id();
                    let Some(manager) = &mut home.apps.manager else { return };
                    let AppsMode::Detail(detail) = &mut manager.mode else { return };
                    if detail.editor_id != detail_id {
                        return;
                    }
                    if detail.webhooks.iter().all(|w| w.id != revealed.info.id) {
                        detail.webhooks.insert(0, revealed.info.clone());
                    }
                    if detail.creating_webhook.as_ref().is_some_and(|f| f.editor_id == form_id) {
                        detail.creating_webhook = None;
                        detail.revealed_webhook = Some(revealed);
                    }
                    // Invalidate any in-flight `apps.listWebhooks` that predates this creation,
                    // and replace it with a fresh fetch if the list was still loading.
                    let needs_refetch = detail.webhooks_loading || !detail.webhooks_loaded;
                    detail.webhooks_request = next_req;
                    if needs_refetch {
                        detail.webhooks_loading = true;
                        detail.webhooks_error = None;
                        Some((detail.app_id, next_req))
                    } else {
                        None
                    }
                };
                if let Some((app_id, request)) = refetch {
                    self.fetch_app_webhooks(app_id, request);
                }
                self.ensure_webhook_channel_names(&[channel]);
            }
            Err(error) => {
                if let Some(home) = &mut self.home
                    && let Some(manager) = &mut home.apps.manager
                    && let AppsMode::Detail(detail) = &mut manager.mode
                    && detail.editor_id == detail_id
                    && let Some(form) = detail.creating_webhook.as_mut().filter(|f| f.editor_id == form_id)
                {
                    form.busy = false;
                    form.apply_server_error(&error);
                }
            }
        }
    }

    /// Asks for confirmation before rotating a webhook's secret URL, allowing at most one rotation
    /// at a time per webhook.
    pub fn ask_rotate_webhook(&mut self, webhook_id: WebhookId, name: String) {
        let context = self.home.as_ref().and_then(|home| match &home.apps.manager.as_ref()?.mode {
            AppsMode::Detail(detail) if detail.tab == DetailTab::Webhooks && !detail.rotating_webhooks.contains_key(&webhook_id) => {
                Some((detail.editor_id, detail.webhooks_tab_epoch))
            }
            _ => None,
        });
        let Some((detail_id, tab_epoch)) = context else { return };
        self.confirm = Some(Confirm::new(
            format!("Rotate webhook “{name}”?"),
            "A new secret URL will be created and the current URL will stop working right away.",
            "Rotate webhook",
            move |s: &mut App| s.rotate_webhook(detail_id, tab_epoch, webhook_id),
        ));
    }

    /// Calls `apps.rotateWebhook` for `webhook_id`, rejecting overlapping rotations on the same
    /// webhook and dropping secret reveals if the Webhooks tab was left before the reply arrived.
    fn rotate_webhook(&mut self, detail_id: u64, tab_epoch: u64, webhook_id: WebhookId) {
        let (app_id, rotation_id) = {
            let Some(home) = &mut self.home else { return };
            let rotation_id = home.apps.alloc_id();
            let Some(manager) = &mut home.apps.manager else { return };
            let AppsMode::Detail(detail) = &mut manager.mode else { return };
            if detail.editor_id != detail_id
                || detail.tab != DetailTab::Webhooks
                || detail.webhooks_tab_epoch != tab_epoch
                || detail.rotating_webhooks.contains_key(&webhook_id)
            {
                return;
            }
            detail.rotating_webhooks.insert(webhook_id, rotation_id);
            detail.last_rotation_id = rotation_id;
            (detail.app_id, rotation_id)
        };
        self.backend.call(RotateWebhook { webhook: webhook_id }, move |app, answer| {
            app.finish_rotate_webhook(detail_id, app_id, tab_epoch, webhook_id, rotation_id, answer);
        });
    }

    /// Applies a finished `apps.rotateWebhook` call, updating metadata, invalidating any older
    /// pending `apps.listWebhooks`, and revealing the secret only while the same Webhooks tab
    /// visit and latest rotation remain active.
    fn finish_rotate_webhook(
        &mut self,
        detail_id: u64,
        app_id: BotAppId,
        tab_epoch: u64,
        webhook_id: WebhookId,
        rotation_id: u64,
        answer: Result<CreatedWebhook, ApiError>,
    ) {
        match answer {
            Ok(rotated) => {
                let revealed = self.revealed_webhook(rotated, true);
                let refetch = {
                    let Some(home) = &mut self.home else { return };
                    let next_req = home.apps.alloc_id();
                    let Some(manager) = &mut home.apps.manager else { return };
                    let AppsMode::Detail(detail) = &mut manager.mode else { return };
                    if detail.editor_id != detail_id {
                        return;
                    }
                    let tracked = detail.rotating_webhooks.get(&webhook_id).copied() == Some(rotation_id);
                    if tracked {
                        detail.rotating_webhooks.remove(&webhook_id);
                    }
                    let still_present = if let Some(existing) = detail.webhooks.iter_mut().find(|w| w.id == revealed.info.id) {
                        *existing = revealed.info.clone();
                        true
                    } else if !detail.webhooks_loaded {
                        detail.webhooks.insert(0, revealed.info.clone());
                        true
                    } else {
                        false
                    };
                    // Drop the one-time secret if the person left the Webhooks tab, revoked the
                    // webhook, or started a newer rotation while this request was in flight.
                    if tracked
                        && still_present
                        && detail.tab == DetailTab::Webhooks
                        && detail.webhooks_tab_epoch == tab_epoch
                        && detail.last_rotation_id == rotation_id
                    {
                        detail.creating_webhook = None;
                        detail.revealed_webhook = Some(revealed);
                    }
                    let needs_refetch = detail.webhooks_loading || !detail.webhooks_loaded;
                    detail.webhooks_request = next_req;
                    if needs_refetch {
                        detail.webhooks_loading = true;
                        detail.webhooks_error = None;
                        Some(next_req)
                    } else {
                        None
                    }
                };
                if let Some(request) = refetch {
                    self.fetch_app_webhooks(app_id, request);
                }
            }
            Err(error) => {
                if let Some(home) = &mut self.home
                    && let Some(manager) = &mut home.apps.manager
                    && let AppsMode::Detail(detail) = &mut manager.mode
                    && detail.editor_id == detail_id
                    && detail.rotating_webhooks.get(&webhook_id).copied() == Some(rotation_id)
                {
                    detail.rotating_webhooks.remove(&webhook_id);
                }
                self.toast_error(error.message);
            }
        }
    }

    /// Asks for confirmation before permanently revoking an incoming webhook.
    pub fn ask_revoke_webhook(&mut self, webhook_id: WebhookId, name: String) {
        self.confirm = Some(Confirm::new(
            format!("Revoke webhook “{name}”?"),
            "Requests sent to this webhook URL will stop working permanently. This can't be undone.",
            "Revoke webhook",
            move |s: &mut App| s.revoke_webhook(webhook_id, name.clone()),
        ));
    }

    /// Calls `apps.revokeWebhook`, removes the webhook from the open detail view, and invalidates
    /// any older pending `apps.listWebhooks` fetch.
    fn revoke_webhook(&mut self, webhook_id: WebhookId, name: String) {
        crate::actions::apps::dispatch_revoke_webhook(self, webhook_id, move |app, answer| match answer {
            Ok(_) => {
                let refetch = if let Some(home) = &mut app.home {
                    let next_req = home.apps.alloc_id();
                    if let Some(manager) = &mut home.apps.manager
                        && let AppsMode::Detail(detail) = &mut manager.mode
                    {
                        detail.webhooks.retain(|w| w.id != webhook_id);
                        detail.rotating_webhooks.remove(&webhook_id);
                        if detail.revealed_webhook.as_ref().is_some_and(|r| r.info.id == webhook_id) {
                            detail.revealed_webhook = None;
                        }
                        let needs_refetch = detail.webhooks_loading || !detail.webhooks_loaded;
                        detail.webhooks_request = next_req;
                        if needs_refetch {
                            detail.webhooks_loading = true;
                            detail.webhooks_error = None;
                            Some((detail.app_id, next_req))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((app_id, request)) = refetch {
                    app.fetch_app_webhooks(app_id, request);
                }
                app.toast(format!("Revoked webhook “{name}”."));
            }
            Err(error) => app.toast_error(error.message),
        });
    }

    /// Copies the currently revealed one-time webhook URL to the clipboard without putting it in any toast.
    pub fn copy_revealed_webhook_url(&mut self, tx: &mut Tx) {
        let url = self.home.as_ref().and_then(|home| match &home.apps.manager.as_ref()?.mode {
            AppsMode::Detail(detail) => detail.revealed_webhook.as_ref().map(|r| r.url.expose().to_owned()),
            _ => None,
        });
        if let Some(secret_url) = url {
            tx.copy(&secret_url);
            self.toast("Webhook URL copied.");
        }
    }

    /// Dismisses the one-time revealed webhook URL and clears its secret from memory immediately.
    pub fn dismiss_revealed_webhook(&mut self, tx: &mut Tx) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
        {
            detail.revealed_webhook = None;
            tx.focus_when_shown("app-webhooks-new", false);
        }
    }

    /// Copies the placeholder `curl` example to the clipboard.
    pub fn copy_webhook_curl_example(&mut self, tx: &mut Tx) {
        tx.copy(WEBHOOK_CURL_EXAMPLE);
        self.toast("Example command copied.");
    }

    // TextEdit accessors and field helpers

    /// Mutable access to the apps list search field.
    fn apps_search_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
        {
            return &mut manager.query;
        }
        &mut self.stray
    }

    /// Mutable access to one field inside the open [`AppForm`].
    fn app_form_mut(&mut self, field: AppFormField) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Form(form) = &mut manager.mode
        {
            return match field {
                AppFormField::Name => &mut form.name,
                AppFormField::Description => &mut form.description,
            };
        }
        &mut self.stray
    }

    /// Marks `field` as locally edited and clears its inline error inside [`AppForm`].
    fn clear_app_form_error(&mut self, field: AppFormField) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Form(form) = &mut manager.mode
        {
            match field {
                AppFormField::Name => {
                    form.name_dirty = true;
                    form.name_error = None;
                }
                AppFormField::Description => {
                    form.description_dirty = true;
                    form.description_error = None;
                }
            }
            form.error = None;
        }
    }

    /// Toggles `scope` inside the open [`AppForm`] and marks scopes as locally edited.
    fn toggle_app_scope(&mut self, scope: BotScope) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Form(form) = &mut manager.mode
        {
            form.scopes_dirty = true;
            form.error = None;
            match form.scopes.iter().position(|&s| s == scope) {
                Some(idx) => {
                    form.scopes.remove(idx);
                }
                None => {
                    form.scopes.push(scope);
                    form.scopes = normalize_scopes(&form.scopes);
                }
            }
        }
    }

    /// Mutable access to the token label field inside [`TokenForm`].
    fn token_name_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
            && let Some(form) = &mut detail.creating_token
        {
            return &mut form.name;
        }
        &mut self.stray
    }

    /// Clears the token label inline error when edited.
    fn clear_token_name_error(&mut self) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
            && let Some(form) = &mut detail.creating_token
        {
            form.name_error = None;
            form.error = None;
        }
    }

    /// Mutable access to the webhook label field inside [`WebhookForm`].
    fn webhook_name_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
            && let Some(form) = &mut detail.creating_webhook
        {
            return &mut form.name;
        }
        &mut self.stray
    }

    /// Clears the webhook label inline error when edited.
    fn clear_webhook_name_error(&mut self) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
            && let Some(form) = &mut detail.creating_webhook
        {
            form.name_error = None;
            form.error = None;
        }
    }

    /// Mutable access to the webhook channel filter field inside [`WebhookForm`].
    fn webhook_channel_query_mut(&mut self) -> &mut TextEdit {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
            && let Some(form) = &mut detail.creating_webhook
        {
            return &mut form.channel_query;
        }
        &mut self.stray
    }

    /// Selects `channel` as the target channel inside [`WebhookForm`].
    fn select_webhook_channel(&mut self, channel: ChannelId) {
        if let Some(home) = &mut self.home
            && let Some(manager) = &mut home.apps.manager
            && let AppsMode::Detail(detail) = &mut manager.mode
            && let Some(form) = &mut detail.creating_webhook
        {
            form.channel = Some(channel);
            form.channel_error = None;
            form.error = None;
        }
    }
}

/// Resolves `channel`'s name from joined channels in [`Home::store`] or the cached `channels.browse`
/// lookup table for unjoined public channels.
fn resolve_channel_name(home: &Home, channel: ChannelId) -> Option<&str> {
    home.store
        .channel(channel)
        .map(|entry| entry.channel.name.as_str())
        .or_else(|| home.apps.channel_names.get(&channel).map(String::as_str))
}

/// Resolves `channel`'s kind when known from [`Home::store`], defaulting to [`ChannelKind::Public`].
fn resolve_channel_kind(home: &Home, channel: ChannelId) -> ChannelKind {
    home.store.channel(channel).map_or(ChannelKind::Public, |entry| entry.channel.kind)
}

/// Draws the workspace "Apps" modal dialog when open.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    let Some(home) = &app.home else { return };
    let Some(manager) = &home.apps.manager else { return };
    let k = ui.k;
    let width = (ui.width - 32.0).min(MANAGER_WIDTH);
    let height = (ui.height - 48.0).clamp(400.0, 640.0);

    let no_permission = !home.store.can_manage_apps() || home.apps.forbidden;
    let (title, body) = if no_permission {
        ("Apps".to_owned(), no_permission_view(home, ui))
    } else {
        match &manager.mode {
            AppsMode::List => ("Apps".to_owned(), list_view(app, home, manager, ui)),
            AppsMode::Form(form) => {
                let title = match form.editing.and_then(|id| home.apps.apps.iter().find(|a| a.id == id)) {
                    Some(existing) => format!("Edit {}", existing.name),
                    None => "New app".to_owned(),
                };
                (title, form_view(form, ui))
            }
            AppsMode::Detail(detail) => {
                let title = home.apps.apps.iter().find(|a| a.id == detail.app_id).map_or_else(|| "App".to_owned(), |a| a.name.clone());
                (title, detail_view(app, home, detail, ui))
            }
        }
    };

    let return_key = manager.return_focus.clone().unwrap_or_else(|| "workspace".to_owned());
    Dialog::new("apps-dialog", title)
        .width(width)
        .height(height)
        .open(true)
        .focus_return(return_key)
        .on_key(|s: &mut App, ev: &rune::KeyEvent, tx: &mut Tx| ev.key == Key::Escape && s.close_apps_inner_layer(tx))
        .on_close_tx(|s: &mut App, tx: &mut Tx| s.close_apps(tx))
        .child(body)
        .build(k, &mut ui.layer);
}

/// Draws a high-contrast state pill badge (`"On"` or `"Off"`) with an accessible status label.
fn state_pill(k: &Kit, enabled: bool) -> El {
    let variant = if enabled { BadgeVariant::Accent } else { BadgeVariant::Subtle };
    let text_label = if enabled { "On" } else { "Off" };
    Badge::new(text_label).variant(variant).build(k).role("status").label(if enabled { "State: on" } else { "State: off" })
}

/// Draws the no-permission screen when the current member may not manage workspace apps.
fn no_permission_view(home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let detail = if home.store.me().role == Role::Guest {
        "Guests can't manage apps in this workspace."
    } else {
        match home.store.settings().manage_apps {
            WhoCan::Members => "You don't have permission to manage apps in this workspace.",
            WhoCan::Admins => "Only workspace admins can manage apps in this workspace.",
            WhoCan::Owners => "Only workspace owners can manage apps in this workspace.",
        }
    };
    col()
        .key("apps-no-permission")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(el().w_full().grow(1.0).min_h(0.0).child(widgets::empty(k, &icons::LOCK, "You can't manage apps", detail, None)))
        .child(settings::divider(k))
        .child(dialogs::footer(el(), widgets::quiet(k, "Close", |s: &mut App, tx: &mut Tx| s.close_apps(tx)).key("apps-close")))
}

/// Draws the searchable list of workspace apps, handling loading, error, empty, and active/off rows.
fn list_view(app: &App, home: &Home, manager: &AppsManager, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let query = manager.query.text.trim().to_ascii_lowercase();

    let mut active: Vec<&BotApp> = Vec::new();
    let mut disabled: Vec<&BotApp> = Vec::new();
    for item in &home.apps.apps {
        let scopes_text = scopes_summary(&item.scopes).to_ascii_lowercase();
        let matches = query.is_empty()
            || item.name.to_ascii_lowercase().contains(&query)
            || item.description.to_ascii_lowercase().contains(&query)
            || scopes_text.contains(&query);
        if !matches {
            continue;
        }
        if item.enabled {
            active.push(item);
        } else {
            disabled.push(item);
        }
    }

    let first_key = active.first().or_else(|| disabled.first()).map(|a| format!("app-row-{}", a.id));
    let search = TextInput::new(&manager.query)
        .label("Search apps")
        .placeholder("Search by name, description, or permission")
        .width(None)
        .on_edit(|s: &mut App| s.apps_search_mut())
        .build(k)
        .key("apps-search")
        .on_key_preview(move |s: &mut App, event, tx| {
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            if event.key == Key::Down
                && event.mods == Mods::NONE
                && let Some(target) = &first_key
            {
                tx.focus(target.clone(), true);
                return true;
            }
            false
        });

    let show_top_bar = home.apps.loaded && !home.apps.apps.is_empty();
    let top_bar = show_top_bar.then(|| {
        row()
            .w_full()
            .px(20.0)
            .pb(12.0)
            .gap(10.0)
            .center_y()
            .flex_wrap()
            .child(search.grow(1.0).min_w(180.0))
            .child(widgets::primary(k, "New app", |s: &mut App, tx: &mut Tx| s.open_create_app(tx)).key("apps-new"))
    });

    let body = if home.apps.loading && !home.apps.loaded {
        col().key("apps-loading").w_full().h_full().center().child(widgets::busy(k, "Loading apps…"))
    } else if let Some(error) = &home.apps.error
        && !home.apps.loaded
    {
        col()
            .key("apps-load-error")
            .w_full()
            .h_full()
            .px(24.0)
            .center()
            .gap(12.0)
            .child(el().max_w(420.0).child(widgets::problem(k, error)))
            .child(widgets::secondary(k, "Try again", |s: &mut App| s.load_apps_list()).key("apps-retry"))
    } else if home.apps.apps.is_empty() {
        let action = widgets::primary(k, "Create app", |s: &mut App, tx: &mut Tx| s.open_create_app(tx)).key("apps-empty-create");
        col().key("apps-empty").w_full().h_full().child(widgets::empty(
            k,
            &icons::BOT,
            "No apps yet",
            "Create an app to give integrations a bot user, scoped tokens, and incoming webhooks.",
            Some(action),
        ))
    } else if active.is_empty() && disabled.is_empty() {
        widgets::empty(k, &icons::SEARCH, "No apps match", "Try another name, description, or permission.", None)
    } else {
        let mut sections = col().w_full().px(16.0).pb(16.0).gap(12.0);
        if let Some(error) = &home.apps.error {
            sections = sections.child(
                row()
                    .w_full()
                    .px(4.0)
                    .gap(8.0)
                    .center_y()
                    .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
                    .child(widgets::secondary(k, "Try again", |s: &mut App| s.load_apps_list()).key("apps-retry")),
            );
        }
        if !active.is_empty() {
            let mut active_list = col().w_full().gap(6.0).role("list").label("Active apps").focus_group();
            for item in &active {
                active_list = active_list.child(app_list_row(app, home, item, ui));
            }
            sections = sections.child(active_list);
        }
        if !disabled.is_empty() {
            if !active.is_empty() {
                sections = sections.child(settings::divider(k));
            }
            let heading = row()
                .key("apps-disabled-heading")
                .w_full()
                .px(6.0)
                .center_y()
                .gap(8.0)
                .child(text(format!("Turned off ({})", disabled.len())).font(k.ty.text_small_medium).color(k.c.text_muted))
                .child(
                    text("Tokens and webhooks stay blocked until turned back on")
                        .font(k.ty.text_small)
                        .color(k.c.text_faint)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                );
            let mut disabled_list = col().w_full().gap(6.0).role("list").label("Turned off apps").focus_group();
            for item in &disabled {
                disabled_list = disabled_list.child(app_list_row(app, home, item, ui));
            }
            sections = sections.child(col().w_full().gap(6.0).child(heading).child(disabled_list));
        }
        widgets::scroll(k, "apps-list-scroll", sections)
    };

    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .children(top_bar)
        .child(el().w_full().grow(1.0).min_h(0.0).child(body))
        .child(settings::divider(k))
        .child(dialogs::footer(el(), widgets::quiet(k, "Close", |s: &mut App, tx: &mut Tx| s.close_apps(tx)).key("apps-close")))
}

/// Draws one workspace app row in [`list_view`].
fn app_list_row(app: &App, home: &Home, item: &BotApp, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let id = item.id;
    let enabled = item.enabled;
    let manageable = can_manage_app(home, item);

    let icon_box = row()
        .size(k.text_size(34.0), k.text_size(34.0))
        .radius(k.radius.md)
        .center()
        .fill(if enabled { k.c.text_accent.alpha(0.12) } else { k.c.layer_02 })
        .a11y_hidden()
        .child(icon(&icons::BOT, k.text_size(17.0)).color(if enabled { k.c.text_accent } else { k.c.icon_muted }));

    let title_row = row()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(
            text(item.name.clone()).font(k.ty.ui_medium).color(if enabled { k.c.text_base } else { k.c.text_muted }).truncate().min_w(0.0),
        )
        .child(state_pill(k, enabled));

    let created = format!("Created {}", time::date_long(item.created_at, &app.zone));
    let scopes = scopes_summary(&item.scopes);
    let mut info = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(title_row)
        .children((!item.description.is_empty()).then(|| text(item.description.clone()).font(k.ty.text_small).color(k.c.text_base).wrap()))
        .child(text(scopes).font(k.ty.text_small).color(k.c.text_muted).wrap())
        .child(text(created).font(k.ty.small).color(k.c.text_faint).truncate());
    if !manageable {
        let creator = home.member_name(item.created_by);
        info = info.child(
            text(format!("Created by {creator} · only admins or the creator can manage this app"))
                .font(k.ty.small)
                .color(k.c.text_faint)
                .wrap(),
        );
    }

    let state_word = if enabled { "on" } else { "off" };
    let mut inspect = row()
        .key(format!("app-row-{id}"))
        .grow(1.0)
        .min_w(0.0)
        .gap(12.0)
        .items_start()
        .px(4.0)
        .py(2.0)
        .radius(k.radius.sm)
        .role("listitem")
        .label(format!("{}, {state_word}", item.name))
        .child(icon_box)
        .child(info);
    if manageable {
        inspect = inspect
            .focusable(true)
            .press_on_return()
            .on_press(move |s: &mut App, tx: &mut Tx| s.open_app_detail(id, DetailTab::Tokens, tx));
    }

    let mut container = row()
        .w_full()
        .px(10.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .radius(k.radius.md)
        .border(1.0, k.c.border_weak)
        .fill(if enabled { rune::Color::TRANSPARENT } else { k.c.layer_01 })
        .hover_fill(k.c.hover)
        .child(inspect);

    if manageable {
        let toggle_label = if enabled { "Turn off" } else { "Turn on" };
        let actions = row()
            .gap(4.0)
            .center_y()
            .flex_wrap()
            .child(
                Button::new("Manage")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App, tx: &mut Tx| s.open_app_detail(id, DetailTab::Tokens, tx))
                    .build(k)
                    .key(format!("app-manage-{id}"))
                    .focus_group_item(false),
            )
            .child(
                Button::new("Edit")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App, tx: &mut Tx| s.open_edit_app(id, None, tx))
                    .build(k)
                    .key(format!("app-edit-{id}"))
                    .focus_group_item(false),
            )
            .child(
                Button::new(toggle_label)
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| s.ask_set_app_enabled(id, !enabled))
                    .build(k)
                    .key(format!("app-toggle-{id}"))
                    .focus_group_item(false),
            );
        container = container.child(actions);
    }

    container
}

/// Draws a flush-aligned "Back to apps" button with a left arrow icon.
fn back_bar(k: &Kit, label: &'static str, on_press: impl Fn(&mut App, &mut Tx) + 'static) -> El {
    row().w_full().px(14.0).pb(4.0).center_y().child(
        row()
            .key("apps-back")
            .px(6.0)
            .py(4.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.sm)
            .hover_fill(k.c.hover)
            .role("button")
            .label(label)
            .focusable(true)
            .press_on_return()
            .on_press(on_press)
            .child(icon(&icons::ARROW_LEFT, k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden())
            .child(text(label).font(k.ty.text_small_medium).color(k.c.text_muted)),
    )
}

/// Draws a labelled input row with character counter, optional helper text, and optional inline error.
fn counted_field(
    k: &Kit,
    label: &str,
    limits: (usize, usize),
    control: El,
    help: Option<&str>,
    error: Option<&str>,
    error_key: &'static str,
) -> El {
    let (count, max) = limits;
    let over = count > max;
    let header = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(text(label.to_owned()).font(k.ty.text_small_medium).color(k.c.text_base).grow(1.0).min_w(0.0))
        .child(text(format!("{count}/{max}")).font(k.ty.small).color(if over { k.c.danger.fg } else { k.c.text_faint }));
    let mut stack = col().w_full().gap(5.0).child(header).child(control);
    if let Some(help) = help {
        stack = stack.child(text(help.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap());
    }
    if let Some(error) = error {
        stack = stack.child(el().key(error_key).w_full().child(widgets::problem(k, error)));
    }
    stack
}

/// Draws the create/edit workspace app form with character limits, inline errors, and scope checkboxes.
fn form_view(form: &AppForm, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let submit = |s: &mut App, _: &mut Tx| s.submit_app_form();
    let return_detail = form.return_to_detail;

    let back = back_bar(k, if return_detail.is_some() { "Back to app" } else { "Back to apps" }, move |s, tx| {
        if let Some(app_id) = return_detail {
            s.open_app_detail(app_id, DetailTab::Tokens, tx);
        } else {
            s.back_to_apps_list(tx);
        }
    });

    let name_count = form.name.text.trim().chars().count();
    let name_field = counted_field(
        k,
        "Name",
        (name_count, MAX_NAME),
        TextInput::new(&form.name)
            .label("App name")
            .placeholder("Build Bot")
            .width(None)
            .on_edit(|s: &mut App| s.app_form_mut(AppFormField::Name))
            .on_change(|s: &mut App, _| s.clear_app_form_error(AppFormField::Name))
            .on_submit(submit)
            .build(k)
            .key("app-form-name")
            .on_key_preview(|s: &mut App, event, tx| event.key == Key::Escape && event.mods == Mods::NONE && s.close_top(tx)),
        Some("Shown next to messages posted by this app's bot."),
        form.name_error.as_deref(),
        "app-form-name-error",
    );

    let desc_count = form.description.text.trim().chars().count();
    let desc_field = counted_field(
        k,
        "Description",
        (desc_count, MAX_DESCRIPTION),
        TextInput::new(&form.description)
            .label("App description")
            .placeholder("What this app posts or reads (optional)")
            .width(None)
            .on_edit(|s: &mut App| s.app_form_mut(AppFormField::Description))
            .on_change(|s: &mut App, _| s.clear_app_form_error(AppFormField::Description))
            .on_submit(submit)
            .build(k)
            .key("app-form-description")
            .on_key_preview(|s: &mut App, event, tx| event.key == Key::Escape && event.mods == Mods::NONE && s.close_top(tx)),
        None,
        form.description_error.as_deref(),
        "app-form-description-error",
    );

    let mut scope_rows = col().w_full().gap(8.0).padding(12.0);
    for (idx, scope) in BotScope::ALL.into_iter().enumerate() {
        if idx > 0 {
            scope_rows = scope_rows.child(settings::divider(k));
        }
        let checked = form.scopes.contains(&scope);
        let box_el = Checkbox::new(checked)
            .label(scope_label(scope))
            .description(scope_sentence(scope))
            .wrap()
            .on_toggle(move |s: &mut App| s.toggle_app_scope(scope))
            .build(k)
            .key(scope_key(scope));
        scope_rows = scope_rows.child(box_el);
    }

    let scopes_block = col()
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(text("Bot token permissions").font(k.ty.text_small_medium).color(k.c.text_base).grow(1.0).min_w(0.0))
                .child(text(format!("{} of {} selected", form.scopes.len(), BotScope::ALL.len())).font(k.ty.small).color(k.c.text_faint)),
        )
        .child(
            text("Changing permissions updates every token for this app right away. Leave all unchecked for a webhook-only app.")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .wrap(),
        )
        .child(el().w_full().radius(k.radius.md).border(1.0, k.c.border_weak).fill(k.c.layer_01).child(scope_rows));

    let mut fields = col().w_full().px(20.0).pb(16.0).gap(14.0).child(name_field).child(desc_field).child(scopes_block);
    if let Some(error) = &form.error {
        fields = fields.child(el().key("app-form-error").w_full().child(widgets::problem(k, error)));
    }

    let is_edit = form.editing.is_some();
    let act = if form.busy {
        widgets::busy(k, if is_edit { "Saving…" } else { "Creating…" })
    } else {
        widgets::primary(k, if is_edit { "Save changes" } else { "Create app" }, |s: &mut App| s.submit_app_form()).key("app-form-submit")
    };

    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(back)
        .child(el().w_full().grow(1.0).min_h(0.0).child(widgets::scroll(k, "app-form-scroll", fields)))
        .child(settings::divider(k))
        .child(dialogs::footer(
            widgets::quiet(k, "Cancel", move |s: &mut App, tx: &mut Tx| {
                if let Some(app_id) = return_detail {
                    s.open_app_detail(app_id, DetailTab::Tokens, tx);
                } else {
                    s.back_to_apps_list(tx);
                }
            })
            .key("app-form-cancel"),
            act,
        ))
}

/// Draws the detail screen for one app with header, enable/disable toggle, and Tokens / Webhooks tabs.
fn detail_view(app: &App, home: &Home, detail: &AppDetail, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let back = back_bar(k, "Back to apps", |s, tx| s.back_to_apps_list(tx));

    let Some(bot_app) = home.apps.apps.iter().find(|a| a.id == detail.app_id) else {
        return col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(back)
            .child(el().w_full().grow(1.0).min_h(0.0).child(widgets::empty(
                k,
                &icons::BOT,
                "App not found",
                "This app is no longer available.",
                None,
            )))
            .child(settings::divider(k))
            .child(dialogs::footer(el(), widgets::quiet(k, "Close", |s: &mut App, tx: &mut Tx| s.close_apps(tx)).key("apps-close")));
    };

    let app_id = bot_app.id;
    let enabled = bot_app.enabled;

    let icon_box = row()
        .size(k.text_size(36.0), k.text_size(36.0))
        .radius(k.radius.md)
        .center()
        .fill(if enabled { k.c.text_accent.alpha(0.14) } else { k.c.layer_02 })
        .a11y_hidden()
        .child(icon(&icons::BOT, k.text_size(18.0)).color(if enabled { k.c.text_accent } else { k.c.icon_muted }));

    let mut header_info = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(
            row()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(text(bot_app.name.clone()).font(k.ty.body_medium).color(k.c.text_base).wrap())
                .child(state_pill(k, enabled)),
        )
        .children(
            (!bot_app.description.is_empty()).then(|| text(bot_app.description.clone()).font(k.ty.text_small).color(k.c.text_muted).wrap()),
        )
        .child(
            text(format!("{} · Created {}", scopes_summary(&bot_app.scopes), time::date_long(bot_app.created_at, &app.zone)))
                .font(k.ty.small)
                .color(k.c.text_faint)
                .wrap(),
        );

    if !enabled {
        header_info = header_info.child(
            row().key("app-detail-off-notice").pt(4.0).child(
                text("This app is turned off. Turn it on to use or create tokens and webhooks.")
                    .font(k.ty.text_small)
                    .color(k.c.danger.fg)
                    .wrap(),
            ),
        );
    }

    let header_actions = row()
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(
            Button::new("Edit")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App, tx: &mut Tx| s.open_edit_app(app_id, Some(app_id), tx))
                .build(k)
                .key("app-detail-edit"),
        )
        .child(
            Button::new(if enabled { "Turn off" } else { "Turn on" })
                .variant(if enabled { ButtonVariant::Ghost } else { ButtonVariant::Contrast })
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.ask_set_app_enabled(app_id, !enabled))
                .build(k)
                .key("app-detail-toggle"),
        );

    let header =
        row().w_full().px(20.0).pb(8.0).gap(12.0).items_start().flex_wrap().child(icon_box).child(header_info).child(header_actions);

    let selected_idx = match detail.tab {
        DetailTab::Tokens => 0,
        DetailTab::Webhooks => 1,
        DetailTab::Commands => 2,
    };
    let tabs = SegmentedControl::new(&["Tokens", "Webhooks", "Commands"], Some(selected_idx))
        .key("app-detail-tabs")
        .label("App sections")
        .as_tabs()
        .fit()
        .segment_key(0, "app-tab-tokens")
        .segment_key(1, "app-tab-webhooks")
        .segment_key(2, "app-tab-commands")
        .on_pick(|s: &mut App, idx: usize, _| {
            let tab = match idx {
                0 => DetailTab::Tokens,
                1 => DetailTab::Webhooks,
                _ => DetailTab::Commands,
            };
            s.select_app_detail_tab(tab);
        })
        .build(k);

    let tab_bar = row().w_full().px(20.0).pb(8.0).child(tabs);

    let tab_body = match detail.tab {
        DetailTab::Tokens => tokens_tab_view(app, bot_app, detail, ui),
        DetailTab::Webhooks => webhooks_tab_view(app, home, bot_app, detail, ui),
        DetailTab::Commands => commands::view(ui.k, bot_app, &detail.commands),
    };

    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(back)
        .child(header)
        .child(tab_bar)
        .child(settings::divider(k))
        .child(el().w_full().grow(1.0).min_h(0.0).child(tab_body))
        .child(settings::divider(k))
        .child(dialogs::footer(el(), widgets::quiet(k, "Close", |s: &mut App, tx: &mut Tx| s.close_apps(tx)).key("apps-close")))
}

/// Draws the Tokens tab inside [`detail_view`]: one-time secret box, new-token form, and token list.
fn tokens_tab_view(app: &App, bot_app: &BotApp, detail: &AppDetail, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let mut stack = col().w_full().px(20.0).py(14.0).gap(12.0);

    if let Some(revealed) = &detail.revealed_token {
        stack = stack.child(revealed_token_card(k, revealed));
    }

    let mut heading = row().w_full().gap(8.0).center_y().flex_wrap().child(
        col().grow(1.0).min_w(160.0).gap(2.0).child(text("Bot tokens").font(k.ty.ui_medium).color(k.c.text_base)).child(
            text("Use a bot token in the Authorization header to call scoped API methods.")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .wrap(),
        ),
    );
    if detail.creating_token.is_none() {
        let mut new_btn =
            Button::new("New token").variant(ButtonVariant::Contrast).control_size(ControlSize::Small).disabled(!bot_app.enabled);
        if bot_app.enabled {
            new_btn = new_btn.on_press(|s: &mut App, tx: &mut Tx| s.open_create_token(tx));
        }
        heading = heading.child(new_btn.build(k).key("app-tokens-new"));
    }
    stack = stack.child(heading);

    if let Some(form) = &detail.creating_token {
        stack = stack.child(create_token_form_card(k, form));
    }

    let list_section = if detail.tokens_loading && !detail.tokens_loaded && detail.tokens.is_empty() {
        row().key("app-tokens-loading").w_full().py(24.0).center().child(widgets::busy(k, "Loading tokens…"))
    } else if let Some(error) = &detail.tokens_error
        && !detail.tokens_loaded
        && detail.tokens.is_empty()
    {
        col()
            .key("app-tokens-error")
            .w_full()
            .py(16.0)
            .gap(10.0)
            .items_start()
            .child(widgets::problem(k, error))
            .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_app_tokens()).key("app-tokens-retry"))
    } else if detail.tokens.is_empty() {
        col().key("app-tokens-empty").w_full().py(18.0).items_center().gap(6.0).child(
            text("No active tokens yet. Create one to connect a bot script or service.")
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap()
                .align(rune::Align::Center),
        )
    } else {
        let mut rows = col().w_full().gap(6.0).role("list").label("Bot tokens");
        for token in &detail.tokens {
            let token_id = token.id;
            let token_name = token.name.clone();
            let created = format!("Created {}", time::date_long(token.created_at, &app.zone));
            let last_used = match token.last_used_at {
                Some(at) => format!("Last used {}", time::ago(at, app.now, &app.zone)),
                None => "Never used".to_owned(),
            };
            rows = rows.child(
                row()
                    .key(format!("app-token-row-{token_id}"))
                    .w_full()
                    .px(12.0)
                    .py(10.0)
                    .gap(10.0)
                    .center_y()
                    .flex_wrap()
                    .radius(k.radius.md)
                    .border(1.0, k.c.border_weak)
                    .child(icon(&icons::KEY, k.text_size(15.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(160.0)
                            .gap(2.0)
                            .child(text(token.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                            .child(text(format!("{created} · {last_used}")).font(k.ty.text_small).color(k.c.text_muted).wrap()),
                    )
                    .child(
                        Button::new("Revoke")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut App| s.ask_revoke_token(token_id, token_name.clone()))
                            .build(k)
                            .key(format!("app-token-revoke-{token_id}")),
                    ),
            );
        }
        rows
    };

    stack = stack.child(list_section);
    widgets::scroll(k, "app-tokens-scroll", stack)
}

/// Draws the one-time revealed bot token banner with Copy and Done buttons.
fn revealed_token_card(k: &Kit, revealed: &RevealedToken) -> El {
    let buttons = row()
        .w_full()
        .gap(8.0)
        .justify_end()
        .flex_wrap()
        .child(widgets::quiet(k, "Done", |s: &mut App, tx: &mut Tx| s.dismiss_revealed_token(tx)).key("app-token-dismiss"))
        .child(widgets::primary(k, "Copy token", |s: &mut App, tx: &mut Tx| s.copy_revealed_token(tx)).key("app-token-copy"));
    secret_card(k, &revealed.token, format!("Copy “{}” now", revealed.info.name), "You can only see this token once.", buttons)
        .key("app-token-revealed")
}

/// Keeps the secret selectable and offers explicit copy and dismissal controls.
fn secret_card(k: &Kit, secret: &Secret, title: String, detail: &str, buttons: El) -> El {
    let secret_box =
        row().w_full().px(12.0).py(10.0).radius(k.radius.sm).fill(k.c.bg_base).border(1.0, k.c.border_base).child(
            text(secret.expose().to_owned()).font(k.ty.mono).color(k.c.text_base).selectable(true).wrap_anywhere().grow(1.0).min_w(0.0),
        );

    col()
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.text_accent.alpha(0.55))
        .role("status")
        .child(Callout::warning().title(title).description(detail.to_owned()).build(k))
        .child(secret_box)
        .child(buttons)
}

/// Draws the inline form for naming and issuing a new bot token.
fn create_token_form_card(k: &Kit, form: &TokenForm) -> El {
    let count = form.name.text.trim().chars().count();
    let name_field = counted_field(
        k,
        "Token name",
        (count, MAX_LABEL),
        TextInput::new(&form.name)
            .label("Token name")
            .placeholder("CI deploy runner")
            .width(None)
            .on_edit(|s: &mut App| s.token_name_mut())
            .on_change(|s: &mut App, _| s.clear_token_name_error())
            .on_submit(|s: &mut App, _| s.submit_create_token())
            .build(k)
            .key("app-token-name")
            .on_key_preview(|s: &mut App, event, tx| event.key == Key::Escape && event.mods == Mods::NONE && s.close_top(tx)),
        Some("Describe where this token is used so you can revoke it safely later."),
        form.name_error.as_deref(),
        "app-token-name-error",
    );

    let act = if form.busy {
        widgets::busy(k, "Creating…")
    } else {
        widgets::primary(k, "Create token", |s: &mut App| s.submit_create_token()).key("app-token-submit")
    };

    let mut card = col()
        .key("app-token-form")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(name_field);
    if let Some(error) = &form.error {
        card = card.child(el().key("app-token-error").w_full().child(widgets::problem(k, error)));
    }
    card.child(
        row()
            .w_full()
            .gap(8.0)
            .justify_end()
            .flex_wrap()
            .child(widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| s.cancel_create_token(tx)).key("app-token-cancel"))
            .child(act),
    )
}

/// Draws the Webhooks tab inside [`detail_view`]: one-time URL banner, new-webhook channel picker,
/// webhooks grouped by channel, and a copyable `curl` example with placeholder URL.
fn webhooks_tab_view(app: &App, home: &Home, bot_app: &BotApp, detail: &AppDetail, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let mut stack = col().w_full().px(20.0).py(14.0).gap(12.0);

    if let Some(revealed) = &detail.revealed_webhook {
        stack = stack.child(revealed_webhook_card(k, home, revealed));
    }

    let mut heading = row().w_full().gap(8.0).center_y().flex_wrap().child(
        col().grow(1.0).min_w(160.0).gap(2.0).child(text("Incoming webhooks").font(k.ty.ui_medium).color(k.c.text_base)).child(
            text("Post messages into one fixed channel with an HTTP request, without a bot token.")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .wrap(),
        ),
    );
    if detail.creating_webhook.is_none() {
        let mut new_btn =
            Button::new("New webhook").variant(ButtonVariant::Contrast).control_size(ControlSize::Small).disabled(!bot_app.enabled);
        if bot_app.enabled {
            new_btn = new_btn.on_press(|s: &mut App, tx: &mut Tx| s.open_create_webhook(tx));
        }
        heading = heading.child(new_btn.build(k).key("app-webhooks-new"));
    }
    stack = stack.child(heading);

    if let Some(form) = &detail.creating_webhook {
        stack = stack.child(create_webhook_form_card(k, home, form));
    }

    let list_section = if detail.webhooks_loading && !detail.webhooks_loaded && detail.webhooks.is_empty() {
        row().key("app-webhooks-loading").w_full().py(24.0).center().child(widgets::busy(k, "Loading webhooks…"))
    } else if let Some(error) = &detail.webhooks_error
        && !detail.webhooks_loaded
        && detail.webhooks.is_empty()
    {
        col()
            .key("app-webhooks-error")
            .w_full()
            .py(16.0)
            .gap(10.0)
            .items_start()
            .child(widgets::problem(k, error))
            .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_app_webhooks()).key("app-webhooks-retry"))
    } else if detail.webhooks.is_empty() {
        col().key("app-webhooks-empty").w_full().py(18.0).items_center().gap(6.0).child(
            text("No incoming webhooks yet. Add one to post updates into a channel.")
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap()
                .align(rune::Align::Center),
        )
    } else {
        // Group webhooks by target channel name (sorted alphabetically) so admins see every hook
        // organized by where it posts.
        let mut by_channel: BTreeMap<(String, ChannelId), Vec<&WebhookInfo>> = BTreeMap::new();
        for hook in &detail.webhooks {
            let name = resolve_channel_name(home, hook.channel).unwrap_or("channel").to_owned();
            by_channel.entry((name, hook.channel)).or_default().push(hook);
        }

        let mut groups_col = col().w_full().gap(12.0).role("list").label("Incoming webhooks by channel");
        for ((ch_name, ch_id), hooks) in by_channel {
            let kind = resolve_channel_kind(home, ch_id);
            let ch_header = row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(icon(widgets::channel_icon(kind), k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(ch_name).font(k.ty.text_small_medium).color(k.c.text_base));

            let mut channel_rows = col().w_full().gap(6.0);
            for hook in hooks {
                let hook_id = hook.id;
                let hook_name = hook.name.clone();
                let rotate_name = hook.name.clone();
                let mut meta = vec![format!("Created {}", time::date_long(hook.created_at, &app.zone))];
                if let Some(rotated_at) = hook.rotated_at {
                    meta.push(format!("Rotated {}", time::ago(rotated_at, app.now, &app.zone)));
                }
                match hook.last_used_at {
                    Some(at) => meta.push(format!("Last used {}", time::ago(at, app.now, &app.zone))),
                    None => meta.push("Never used".to_owned()),
                }

                let rotating = detail.rotating_webhooks.contains_key(&hook_id);
                let mut rotate_btn = Button::new(if rotating { "Rotating…" } else { "Rotate" })
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .disabled(rotating);
                if !rotating {
                    rotate_btn = rotate_btn.on_press(move |s: &mut App| s.ask_rotate_webhook(hook_id, rotate_name.clone()));
                }
                channel_rows = channel_rows.child(
                    row()
                        .key(format!("app-webhook-row-{hook_id}"))
                        .w_full()
                        .px(12.0)
                        .py(10.0)
                        .gap(10.0)
                        .center_y()
                        .flex_wrap()
                        .radius(k.radius.md)
                        .border(1.0, k.c.border_weak)
                        .child(icon(&icons::WEBHOOK, k.text_size(15.0)).color(k.c.icon_muted).a11y_hidden())
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(160.0)
                                .gap(2.0)
                                .child(text(hook.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                                .child(text(meta.join(" · ")).font(k.ty.text_small).color(k.c.text_muted).wrap()),
                        )
                        .child(
                            row().gap(4.0).center_y().child(rotate_btn.build(k).key(format!("app-webhook-rotate-{hook_id}"))).child(
                                Button::new("Revoke")
                                    .variant(ButtonVariant::Ghost)
                                    .control_size(ControlSize::Small)
                                    .on_press(move |s: &mut App| s.ask_revoke_webhook(hook_id, hook_name.clone()))
                                    .build(k)
                                    .key(format!("app-webhook-revoke-{hook_id}")),
                            ),
                        ),
                );
            }
            groups_col = groups_col
                .child(col().key(format!("app-webhook-channel-group-{ch_id}")).w_full().gap(6.0).child(ch_header).child(channel_rows));
        }
        groups_col
    };

    stack = stack.child(list_section).child(curl_example_card(k));
    widgets::scroll(k, "app-webhooks-scroll", stack)
}

/// Draws the one-time revealed incoming webhook URL card with Copy and Done buttons.
fn revealed_webhook_card(k: &Kit, home: &Home, revealed: &RevealedWebhook) -> El {
    let channel_label =
        resolve_channel_name(home, revealed.info.channel).map_or_else(|| "the selected channel".to_owned(), |name| format!("#{name}"));
    let title = if revealed.rotated {
        format!("New URL for “{}”", revealed.info.name)
    } else {
        format!("Copy webhook URL for “{}”", revealed.info.name)
    };
    let description = if revealed.rotated {
        format!("The previous URL stopped working right away. Copy this new URL for {channel_label} now — it can't be shown again.")
    } else {
        format!("Posts sent to this URL appear in {channel_label}. Copy it now — it can't be shown again after you close this view.")
    };

    let url_box = row().w_full().px(12.0).py(10.0).radius(k.radius.sm).fill(k.c.bg_base).border(1.0, k.c.border_base).child(
        text(revealed.url.expose().to_owned()).font(k.ty.mono).color(k.c.text_base).selectable(true).wrap_anywhere().grow(1.0).min_w(0.0),
    );

    col()
        .key("app-webhook-revealed")
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.text_accent.alpha(0.55))
        .role("status")
        .child(Callout::warning().title(title).description(description).build(k))
        .child(url_box)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .justify_end()
                .flex_wrap()
                .child(widgets::quiet(k, "Done", |s: &mut App, tx: &mut Tx| s.dismiss_revealed_webhook(tx)).key("app-webhook-dismiss"))
                .child(
                    widgets::primary(k, "Copy URL", |s: &mut App, tx: &mut Tx| s.copy_revealed_webhook_url(tx)).key("app-webhook-copy-url"),
                ),
        )
}

/// Draws the inline form for creating an incoming webhook with a server-backed channel picker.
fn create_webhook_form_card(k: &Kit, home: &Home, form: &WebhookForm) -> El {
    let count = form.name.text.trim().chars().count();
    let name_field = counted_field(
        k,
        "Webhook name",
        (count, MAX_LABEL),
        TextInput::new(&form.name)
            .label("Webhook name")
            .placeholder("GitHub deploys")
            .width(None)
            .on_edit(|s: &mut App| s.webhook_name_mut())
            .on_change(|s: &mut App, _| s.clear_webhook_name_error())
            .on_submit(|s: &mut App, _| s.submit_create_webhook())
            .build(k)
            .key("app-webhook-name")
            .on_key_preview(|s: &mut App, event, tx| event.key == Key::Escape && event.mods == Mods::NONE && s.close_top(tx)),
        None,
        form.name_error.as_deref(),
        "app-webhook-name-error",
    );

    // Combine joined non-archived channels from `Store` with any channels loaded from `channels.browse`.
    let mut channels: Vec<Channel> = Vec::new();
    let mut seen = HashSet::new();
    for entry in home.store.channels() {
        if !entry.channel.kind.is_direct() && !entry.channel.archived && seen.insert(entry.channel.id) {
            channels.push(entry.channel.clone());
        }
    }
    for ch in &form.browsed_channels {
        if !ch.kind.is_direct() && !ch.archived && seen.insert(ch.id) {
            channels.push(ch.clone());
        }
    }
    channels.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

    let query = form.channel_query.text.trim().to_ascii_lowercase();
    let filtered: Vec<&Channel> = channels
        .iter()
        .filter(|ch| query.is_empty() || ch.name.to_ascii_lowercase().contains(&query) || ch.purpose.to_ascii_lowercase().contains(&query))
        .collect();

    let channel_search = TextInput::new(&form.channel_query)
        .label("Search channels")
        .placeholder("Search channels by name")
        .width(None)
        .on_edit(|s: &mut App| s.webhook_channel_query_mut())
        .on_change(|s: &mut App, _| s.search_webhook_channels())
        .build(k)
        .key("app-webhook-channel-search")
        .on_key_preview(|s: &mut App, event, tx| event.key == Key::Escape && event.mods == Mods::NONE && s.close_top(tx));

    let channel_list = if form.loading_channels && filtered.is_empty() {
        row().w_full().px(10.0).py(12.0).center().child(widgets::busy(k, "Loading channels…"))
    } else if filtered.is_empty()
        && let Some(err) = &form.channels_load_error
    {
        col()
            .w_full()
            .px(10.0)
            .py(10.0)
            .gap(8.0)
            .child(widgets::problem(k, err))
            .child(widgets::secondary(k, "Try again", |s: &mut App| s.search_webhook_channels()).key("app-webhook-channels-retry"))
    } else if filtered.is_empty() {
        row().w_full().px(10.0).py(10.0).child(text("No matching channels.").font(k.ty.text_small).color(k.c.text_muted))
    } else {
        let mut rows = col().w_full().gap(1.0).padding(4.0).role("radiogroup").label("Target channel").focus_group();
        for ch in &filtered {
            let cid = ch.id;
            let chosen = form.channel == Some(cid);
            let mark_size = k.text_size(15.0).min(20.0);
            let mark =
                if chosen { icon(&icons::CHECK, mark_size).color(k.c.text_accent).a11y_hidden() } else { el().size(mark_size, mark_size) };
            rows = rows.child(
                row()
                    .key(format!("app-webhook-channel-{cid}"))
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .gap(8.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .hover_fill(k.c.hover)
                    .role("radio")
                    .label(format!("#{}", ch.name))
                    .checked(chosen)
                    .focusable(true)
                    .press_on_return()
                    .on_press(move |s: &mut App| s.select_webhook_channel(cid))
                    .child(icon(widgets::channel_icon(ch.kind), k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(
                        text(ch.name.clone())
                            .font(if chosen { k.ty.ui_medium } else { k.ty.ui })
                            .color(k.c.text_base)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(mark),
            );
        }
        el().w_full().h(132.0).child(widgets::scroll(k, "app-webhook-channels-scroll", rows))
    };

    let selected_label = form
        .channel
        .and_then(|cid| resolve_channel_name(home, cid).map(|name| format!("Channel (#{name})")))
        .unwrap_or_else(|| "Channel".to_owned());

    let pager = if form.loading_more_channels {
        Some(widgets::busy(k, "Loading more…"))
    } else if form.channels_load_error.is_some() && !filtered.is_empty() {
        Some(
            Button::new("Try again")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App| s.more_webhook_channels())
                .build(k)
                .key("app-webhook-channels-retry"),
        )
    } else if form.channels_next.is_some() {
        Some(
            Button::new("Show more")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App| s.more_webhook_channels())
                .build(k)
                .key("app-webhook-channels-more"),
        )
    } else {
        None
    };

    let mut channel_block = col()
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(text(selected_label).font(k.ty.text_small_medium).color(k.c.text_base).grow(1.0).min_w(0.0))
                .children(pager),
        )
        .child(channel_search)
        .child(el().w_full().radius(k.radius.md).border(1.0, k.c.border_weak).fill(k.c.bg_base).child(channel_list));
    if !filtered.is_empty()
        && let Some(err) = &form.channels_load_error
    {
        channel_block = channel_block.child(widgets::problem(k, err));
    }
    if let Some(error) = &form.channel_error {
        channel_block = channel_block.child(el().key("app-webhook-channel-error").w_full().child(widgets::problem(k, error)));
    }

    let act = if form.busy {
        widgets::busy(k, "Creating…")
    } else {
        widgets::primary(k, "Create webhook", |s: &mut App| s.submit_create_webhook()).key("app-webhook-submit")
    };

    let mut card = col()
        .key("app-webhook-form")
        .w_full()
        .padding(14.0)
        .gap(12.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(name_field)
        .child(channel_block);
    if let Some(error) = &form.error {
        card = card.child(el().key("app-webhook-error").w_full().child(widgets::problem(k, error)));
    }
    card.child(
        row()
            .w_full()
            .gap(8.0)
            .justify_end()
            .flex_wrap()
            .child(widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| s.cancel_create_webhook(tx)).key("app-webhook-cancel"))
            .child(act),
    )
}

/// Draws the copyable `curl` example card using a placeholder URL (never a real secret).
fn curl_example_card(k: &Kit) -> El {
    let header = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(
            col().grow(1.0).min_w(160.0).gap(2.0).child(text("Example request").font(k.ty.text_small_medium).color(k.c.text_base)).child(
                text("Replace the placeholder URL with the secret URL shown when you create or rotate a webhook.")
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap(),
            ),
        )
        .child(
            Button::new("Copy example")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App, tx: &mut Tx| s.copy_webhook_curl_example(tx))
                .build(k)
                .key("app-webhook-copy-curl"),
        );

    let snippet = row()
        .w_full()
        .px(12.0)
        .py(10.0)
        .radius(k.radius.sm)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_weak)
        .child(text(WEBHOOK_CURL_EXAMPLE).font(k.ty.mono).color(k.c.text_base).selectable(true).wrap_anywhere().grow(1.0).min_w(0.0));

    col()
        .key("app-webhook-curl")
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(header)
        .child(snippet)
}

#[cfg(test)]
mod tests {
    //! Unit tests for scope descriptions, curl placeholder hygiene, and secret redaction.

    use super::*;
    use rivet_core::samples;

    /// Confirms every `BotScope` has a plain-English label, sentence, and unique checkbox key.
    #[test]
    fn every_scope_has_plain_text_and_unique_key() {
        let mut keys = HashSet::new();
        for scope in BotScope::ALL {
            assert!(!scope_label(scope).is_empty());
            assert!(scope_sentence(scope).ends_with('.'));
            assert!(keys.insert(scope_key(scope)), "duplicate scope key for {scope:?}");
        }
        assert_eq!(scopes_summary(&[]), "Webhooks only (no bot scopes)");
        assert_eq!(scopes_summary(&[BotScope::ChannelsRead, BotScope::MessagesWrite]), "Read channels · Post messages");
    }

    /// Confirms `RevealedToken` and `RevealedWebhook` never expose secret values via `Debug`, and
    /// the curl example uses only placeholders.
    #[test]
    fn secrets_never_appear_in_debug_or_curl_example() {
        let token = RevealedToken { info: samples::bot_token_info(), token: Secret::new("rvb_super_secret_value") };
        let token_dbg = format!("{token:?}");
        assert!(!token_dbg.contains("rvb_super_secret_value"));

        let hook = RevealedWebhook {
            info: samples::webhook_info(),
            url: Secret::new("https://chat.example/hooks/123/rvw_super_secret_value"),
            rotated: false,
        };
        let hook_dbg = format!("{hook:?}");
        assert!(!hook_dbg.contains("rvw_super_secret_value"));

        assert!(WEBHOOK_CURL_EXAMPLE.contains("WEBHOOK_ID"));
        assert!(WEBHOOK_CURL_EXAMPLE.contains("WEBHOOK_SECRET"));
        assert!(!WEBHOOK_CURL_EXAMPLE.contains("rvb_"));
        assert!(!WEBHOOK_CURL_EXAMPLE.contains("rvw_"));
    }
}
