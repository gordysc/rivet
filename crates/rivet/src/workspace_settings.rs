//! Workspace administration. A page owns its drafts, confirmations and one-time credentials.

mod access;
mod archives;
mod audit;
mod data;
mod identity;
pub(crate) mod scenes;

use jiff::Timestamp;
use rivet_core::account::Secret;
use rivet_core::admin::{AuditEntry, InviteInfo};
use rivet_core::compliance::{HoldItemsPage, LegalHold};
use rivet_core::member::Update;
use rivet_core::workspace::{Role, WhoCan, Workspace};
use rivet_core::{AuditLogId, Event, FileId, InviteId, Method, WorkspaceId};
use rune::{TextEdit, Tx};
use uuid::Uuid;

use crate::actions::ReadTarget;
use crate::actions::admin::{UpdateSettings, dispatch_update_settings};
use crate::app::{App, Home};
pub(crate) use data::{Data, policy_label, retention_label};
pub(crate) use identity::Provider;

/// The sections in navigation order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    /// Name, icon and permissions.
    General,
    /// People and access.
    Members,
    /// Email and link invitations.
    Invites,
    /// Organisation identity provider and SCIM.
    SignIn,
    /// Retention and legal holds.
    Data,
    /// Owner-only Slack ZIP review and import history.
    Imports,
    /// Public exports for admins and all exports for owners.
    Exports,
    /// Owner-only history.
    Audit,
}

/// A subpage returns to its section on Escape.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Editor {
    /// Change a person's role or access.
    Member(rivet_core::MemberId),
    /// Invite by link or email.
    Invite,
    /// Change the organisation's identity provider.
    Provider,
    /// Issue a new SCIM token.
    Token,
    /// Create or edit a legal hold.
    Hold(Option<rivet_core::LegalHoldId>),
    /// Inspect the content that a hold protects.
    Items(rivet_core::LegalHoldId),
    /// Inspect the report or configure an import.
    Import(rivet_core::ImportId),
    /// Choose the scope of a new export.
    Export,
    /// Choose a channel and its retention period.
    Channel,
}

/// Only a confirmed action can consume the prepared request.
pub(crate) struct Question {
    /// Names the target.
    pub title: String,
    /// What the server will change.
    pub detail: String,
    /// Button label.
    pub verb: &'static str,
    /// Control to focus on cancellation.
    pub focus: String,
    /// Owns the request until the reader answers.
    run: Box<dyn FnOnce(&mut App)>,
}

/// A value the server never returns a second time.
pub(crate) struct Reveal {
    /// The kind of credential.
    pub label: &'static str,
    /// Absent for the synthetic preview.
    pub value: Option<Secret>,
    /// Control that started creation.
    pub focus: &'static str,
}

/// The general form starts with a snapshot so it can submit only changed fields.
pub(crate) struct General {
    /// Original values.
    pub original: Workspace,
    /// Workspace display name.
    pub name: TextEdit,
    /// A new upload or an explicit removal.
    pub icon: Update<FileId>,
    /// The selected image name, without its path.
    pub image: Option<String>,
    /// Minimum role for channel creation.
    pub channels: WhoCan,
    /// Minimum role for invitations.
    pub invitations: WhoCan,
    /// Comma-separated company domains.
    pub domains: TextEdit,
    /// Whether the app may serve agents on members' computers. Only owners see the choice.
    pub local_agents: bool,
}

impl General {
    /// Copies the editable fields out of the live store.
    fn new(ws: &Workspace) -> Self {
        Self {
            original: ws.clone(),
            name: TextEdit::new(&ws.name),
            icon: Update::Keep,
            image: None,
            channels: ws.settings.create_channels,
            invitations: ws.settings.invite_members,
            domains: TextEdit::new(ws.settings.allowed_domains.join(", ")),
            local_agents: ws.settings.local_agents,
        }
    }
}

/// The open page. Dropping it also discards secrets and invalidates all outstanding requests.
pub struct Settings {
    /// Current navigation selection.
    pub section: Section,
    /// Workspace that issued these requests.
    workspace: WorkspaceId,
    /// A role change invalidates every draft made under the previous permissions.
    pub(crate) role: Role,
    /// Unique even across repeated visits to the same workspace.
    visit: Uuid,
    /// Identifies the most recent request within the current section.
    request: Uuid,
    /// Where Escape returns from the page.
    return_to: Option<String>,
    /// Control that opened the editor.
    pub(crate) origin: String,
    /// A form layered over the list.
    pub(crate) editor: Option<Editor>,
    /// The active confirmation.
    pub(crate) question: Option<Question>,
    /// Present only until dismissal or navigation.
    pub(crate) reveal: Option<Reveal>,
    /// Prevents duplicate submissions.
    pub(crate) busy: bool,
    /// An error suitable for the reader.
    pub(crate) error: Option<String>,
    /// General settings draft.
    pub(crate) general: General,
    /// Search and role filters.
    pub(crate) people: access::People,
    /// Public channels outside the joined set, fetched on demand.
    pub(crate) public_channels: Vec<rivet_core::channel::Channel>,
    /// Next public channel page, if any.
    pub(crate) more_channels: Option<String>,
    /// The current invitation or member form.
    pub(crate) access: access::Access,
    /// Open invitations, newest first.
    pub(crate) invites: Vec<InviteInfo>,
    /// Next page of invites.
    pub(crate) next_invite: Option<InviteId>,
    /// Present only after the server confirms organisation access.
    pub(crate) provider: Option<Provider>,
    /// Whether to retry the organisation access check.
    pub(crate) probe_failed: bool,
    /// SCIM tokens without their secrets.
    pub(crate) tokens: Vec<rivet_core::scim::ScimTokenInfo>,
    /// Label for a new SCIM token.
    pub(crate) token_name: TextEdit,
    /// Optional token end date.
    pub(crate) token_end: TextEdit,
    /// Archive history and unsaved options.
    pub(crate) archives: archives::Archives,
    /// A refused data request hides previously visible records until a fresh visit.
    pub(crate) refused: bool,
    /// Retention and hold forms.
    pub(crate) data: data::Data,
    /// Active and released holds.
    pub(crate) holds: Vec<LegalHold>,
    /// Preserved content for the current hold.
    pub(crate) items: Option<HoldItemsPage>,
    /// Audit filters.
    pub(crate) filters: audit::Filters,
    /// Audit entries, newest first.
    pub(crate) entries: Vec<AuditEntry>,
    /// Cursor for older audit entries.
    pub(crate) next_audit: Option<AuditLogId>,
}

/// Only active workspace administrators may open the page.
pub(crate) fn allowed(home: &Home, now: Timestamp) -> bool {
    let me = home.store.me();
    me.is_active_person(now) && me.role >= Role::Admin
}

impl Settings {
    /// Starts a new visit with no outstanding operations.
    fn new(home: &Home, return_to: Option<String>) -> Self {
        let ws = home.store.workspace();
        Self {
            section: Section::General,
            workspace: ws.id,
            role: home.store.me().role,
            visit: Uuid::new_v4(),
            request: Uuid::new_v4(),
            return_to,
            origin: String::new(),
            editor: None,
            question: None,
            reveal: None,
            busy: false,
            error: None,
            general: General::new(ws),
            people: Default::default(),
            public_channels: Vec::new(),
            more_channels: None,
            access: Default::default(),
            invites: Vec::new(),
            next_invite: None,
            provider: None,
            probe_failed: false,
            tokens: Vec::new(),
            token_name: TextEdit::default(),
            token_end: TextEdit::default(),
            archives: archives::Archives::new(),
            refused: false,
            data: data::Data::new(ws.settings.message_retention),
            holds: Vec::new(),
            items: None,
            filters: Default::default(),
            entries: Vec::new(),
            next_audit: None,
        }
    }

    /// Whether the server has confirmed access to this section.
    pub(crate) fn permits(&self, section: Section) -> bool {
        match section {
            Section::Audit | Section::Imports => self.role == Role::Owner,
            Section::SignIn => self.provider.is_some(),
            _ => true,
        }
    }

    /// Resolves a joined channel first so a live update takes priority over a browse result.
    pub(crate) fn channel<'a>(&'a self, home: &'a Home, id: rivet_core::ChannelId) -> Option<&'a rivet_core::channel::Channel> {
        home.store.channel(id).map(|e| &e.channel).or_else(|| self.public_channels.iter().find(|c| c.id == id))
    }

    /// Updates untouched fields and moves the comparison point for the next save.
    fn merge_workspace(&mut self, workspace: &Workspace) {
        let g = &mut self.general;
        let old = &g.original;
        if g.name.text == old.name && old.name != workspace.name {
            g.name = TextEdit::new(&workspace.name);
        }
        if g.channels == old.settings.create_channels {
            g.channels = workspace.settings.create_channels;
        }
        if g.invitations == old.settings.invite_members {
            g.invitations = workspace.settings.invite_members;
        }
        if g.local_agents == old.settings.local_agents {
            g.local_agents = workspace.settings.local_agents;
        }
        if old.settings.allowed_domains != workspace.settings.allowed_domains && g.domains.text == old.settings.allowed_domains.join(", ") {
            g.domains = TextEdit::new(workspace.settings.allowed_domains.join(", "));
        }
        if old.settings.message_retention != workspace.settings.message_retention
            && self.data.days.text == Data::period(old.settings.message_retention).text
        {
            self.data.days = Data::period(workspace.settings.message_retention);
        }
        // The icon already follows the live store until the reader replaces or removes it.
        g.original = workspace.clone();
    }

    /// Whether a reload would lose something: a form, a question, a one-time secret or the answer
    /// to a request.
    fn in_use(&self) -> bool {
        let g = &self.general;
        let old = &g.original;
        self.busy
            || self.editor.is_some()
            || self.question.is_some()
            || self.reveal.is_some()
            || match self.section {
                Section::General => {
                    g.name.text != old.name
                        || !g.icon.is_keep()
                        || g.channels != old.settings.create_channels
                        || g.invitations != old.settings.invite_members
                        || g.local_agents != old.settings.local_agents
                        || g.domains.text != old.settings.allowed_domains.join(", ")
                }
                Section::Data => self.data.days.text != Data::period(old.settings.message_retention).text,
                _ => false,
            }
    }

    /// Whether the one-time credential dialog owns a real secret.
    #[must_use]
    pub fn has_secret(&self) -> bool {
        self.archives.token.is_some()
            || self.reveal.as_ref().is_some_and(|r| r.value.is_some())
            || self.provider.as_ref().is_some_and(Provider::has_draft_secret)
    }

    /// Returns the cursor the next audit request will use.
    #[must_use]
    pub fn audit_cursor(&self) -> Option<AuditLogId> {
        self.next_audit
    }

    /// Opens one editor and remembers where to return.
    pub(crate) fn edit(&mut self, editor: Editor, origin: impl Into<String>, tx: &mut Tx) {
        if self.busy {
            return;
        }
        self.editor = Some(editor);
        self.origin = origin.into();
        self.error = None;
        tx.focus_when_shown("settings-back", false);
    }

    /// Holds a typed request until the reader confirms the effect.
    pub(crate) fn ask(
        &mut self,
        title: String,
        detail: impl Into<String>,
        verb: &'static str,
        focus: impl Into<String>,
        run: impl FnOnce(&mut App) + 'static,
    ) {
        if self.busy {
            return;
        }
        self.error = None;
        self.question = Some(Question { title, detail: detail.into(), verb, focus: focus.into(), run: Box::new(run) });
    }
}

impl App {
    /// Opens the page from the workspace menu or the quick switcher.
    pub fn open_workspace_settings(&mut self, tx: &mut Tx) {
        if !self.leave_canvas_tx(Self::open_workspace_settings) {
            return;
        }
        let Some(home) = self.home.as_mut().filter(|h| allowed(h, self.now)) else { return };
        home.later.open = false;
        home.later.schedule_menu = None;
        home.activity.close();
        home.threads_page.close();
        let focus = if self.quick_switcher.open { self.quick_switcher.return_focus.take() } else { Some("workspace".into()) };
        self.workspace_settings = Some(Settings::new(home, focus));
        self.workspace_menu = false;
        self.inspector_over_utility = false;
        self.quick_switcher.close();
        self.search.close();
        self.browser.close();
        self.directory.close();
        self.file_browser.close();
        self.probe_provider();
        tx.focus_when_shown("settings-General", false);
        self.changed();
    }

    /// Changes section and discards drafts. The access check can finish across section changes.
    pub fn select_settings(&mut self, section: Section) {
        let (Some(home), Some(old)) = (&self.home, &mut self.workspace_settings) else { return };
        if !allowed(home, self.now) || !old.permits(section) || old.role != home.store.me().role {
            return;
        }
        let mut page = Settings::new(home, old.return_to.take());
        page.visit = old.visit;
        page.section = section;
        page.probe_failed = old.probe_failed;
        page.provider = old.provider.take().map(Provider::reset);
        self.workspace_settings = Some(page);
        match section {
            Section::Invites => self.load_invites(),
            Section::SignIn => self.load_tokens(),
            Section::Audit => self.load_audit(),
            Section::Imports => self.load_imports(),
            Section::Exports => self.load_exports(),
            Section::Data if home.store.me().role == Role::Owner => self.load_holds(),
            _ => {}
        }
    }

    /// Adds one page of unjoined public channels to the local choices.
    pub(crate) fn browse_settings_channels(&mut self) {
        use rivet_core::channel::{Browse, BrowseFilter};
        let Some(p) = &self.workspace_settings else { return };
        let after = p.more_channels.clone();
        self.settings_call(Browse { after, filter: BrowseFilter::NotJoined, ..Default::default() }, |app, out| {
            if let Some(p) = &mut app.workspace_settings {
                p.public_channels.extend(out.channels.into_iter().map(|e| e.channel));
                p.more_channels = out.next;
            }
        });
    }

    /// Checks the role again after a fresh boot or gateway update.
    ///
    /// The same role keeps a form, a question or a one-time secret that is open. Otherwise the
    /// section loads again, because the lists may have changed while the app was offline.
    pub(crate) fn refresh_settings_access(&mut self) {
        let Some(page) = &mut self.workspace_settings else { return };
        let Some(home) = self.home.as_ref().filter(|h| allowed(h, self.now) && h.store.workspace().id == page.workspace) else {
            self.workspace_settings = None;
            return;
        };
        if page.role == home.store.me().role && page.in_use() {
            page.merge_workspace(home.store.workspace());
            return;
        }
        let section = page.section;
        self.workspace_settings = Some(Settings::new(home, page.return_to.take()));
        self.probe_provider();
        self.select_settings(section);
    }

    /// Store-backed lists update in place. Close drafts if the target or permission changes.
    pub(crate) fn settings_event(&mut self, event: &Event) {
        let (Some(home), Some(page)) = (&self.home, &mut self.workspace_settings) else { return };
        if !allowed(home, self.now) || page.role != home.store.me().role {
            self.refresh_settings_access();
            return;
        }
        match event {
            Event::WorkspaceUpdated { .. } if matches!(page.section, Section::General | Section::Data) => {
                page.merge_workspace(home.store.workspace());
            }
            Event::WorkspaceUpdated { .. } if page.section == Section::Invites && !page.in_use() => self.select_settings(Section::Invites),
            Event::MemberRemoved { member } if page.editor == Some(Editor::Member(*member)) => self.select_settings(Section::Members),
            Event::ChannelUpdated { channel } if page.public_channels.iter().any(|c| c.id == channel.id) => {
                page.public_channels.retain(|c| c.id != channel.id);
                if channel.kind == rivet_core::channel::ChannelKind::Public && !channel.archived {
                    page.public_channels.push(channel.clone());
                }
            }
            // While a change is on its way, its answer closes the form and confirms it.
            Event::MemberUpdated { member } if page.editor == Some(Editor::Member(member.id)) && !page.busy => {
                self.select_settings(Section::Members)
            }
            Event::MemberUpdated { .. } if page.section == Section::Invites && !page.in_use() => self.select_settings(Section::Invites),
            Event::ChannelLeft { channel } | Event::ChannelDeleted { channel } if page.section == Section::Data => {
                page.public_channels.retain(|c| c.id != *channel);
                if page.data.channel == Some(*channel) || page.data.target == Some(rivet_core::compliance::HoldTarget::Channel(*channel)) {
                    page.question = None;
                    page.data.channel = None;
                    page.data.target = None;
                    page.error = Some("That channel is unavailable. Choose another channel.".into());
                }
            }
            Event::ChannelLeft { channel } | Event::ChannelDeleted { channel } if page.section == Section::Exports => {
                page.public_channels.retain(|c| c.id != *channel);
                if page.archives.export.channels.contains(channel) {
                    page.question = None;
                    page.error = Some("A selected channel is unavailable. Review the selection before you export.".into());
                }
            }
            Event::ChannelLeft { channel } | Event::ChannelDeleted { channel }
                if page.access.channels.contains(channel) || page.public_channels.iter().any(|c| c.id == *channel) =>
            {
                let section = page.section;
                self.select_settings(section)
            }
            _ => {}
        }
    }

    /// A confirmation or secret owns focus above the section.
    #[must_use]
    pub fn settings_dialog_open(&self) -> bool {
        self.workspace_settings.as_ref().is_some_and(|p| p.question.is_some() || p.reveal.is_some())
    }

    /// Closes exactly one layer and returns focus to its opener.
    pub(crate) fn close_settings_layer(&mut self, tx: &mut Tx) {
        let Some(page) = &mut self.workspace_settings else { return };
        if let Some(q) = page.question.take() {
            tx.focus_when_shown(q.focus, false);
        } else if let Some(r) = page.reveal.take() {
            tx.focus_when_shown(r.focus, false);
        } else if page.editor.take().is_some() {
            page.request = Uuid::new_v4();
            page.busy = false;
            page.error = None;
            page.items = None;
            page.archives.reset_form();
            page.data.channel = None;
            page.access = Default::default();
            page.provider = page.provider.take().map(Provider::reset);
            tx.focus_when_shown(page.origin.clone(), false);
        } else {
            let focus = page.return_to.take();
            self.workspace_settings = None;
            self.restore_focus(focus, tx);
            self.changed();
        }
    }

    /// Consumes the prepared operation exactly once.
    pub(crate) fn confirm_settings(&mut self) {
        if let Some(question) = self.workspace_settings.as_mut().and_then(|page| page.question.take()) {
            (question.run)(self);
        }
    }

    /// Starts a request only for the current role and workspace.
    fn begin_settings(&mut self) -> Option<Uuid> {
        let home = self.home.as_ref()?;
        let page = self.workspace_settings.as_mut()?;
        if page.is_data_section() && home.connection == crate::app::Connection::Offline {
            page.error = Some("Reconnect to load or change workspace data.".into());
            return None;
        }
        if page.refused
            || page.busy
            || !allowed(home, self.now)
            || page.workspace != home.store.workspace().id
            || page.role != home.store.me().role
        {
            return None;
        }
        page.request = Uuid::new_v4();
        page.busy = true;
        page.error = None;
        Some(page.request)
    }

    /// Rejects an answer after navigation, cancellation or a change in privileges.
    fn current_settings(&mut self, id: Uuid) -> Option<&mut Settings> {
        let home = self.home.as_ref()?;
        self.workspace_settings.as_mut().filter(|p| {
            p.request == id && p.workspace == home.store.workspace().id && p.role == home.store.me().role && allowed(home, self.now)
        })
    }

    /// Runs a typed method. The callback owns the result and runs only for a current request.
    fn settings_call<M: Method>(&mut self, method: M, done: impl FnOnce(&mut App, M::Output) + Send + 'static) {
        let Some(id) = self.begin_settings() else { return };
        self.backend.call(method, move |app, answer| {
            let Some(page) = app.current_settings(id) else { return };
            page.busy = false;
            match answer {
                Ok(output) => done(app, output),
                Err(error) => {
                    page.fail_data_request(error);
                }
            }
        });
    }

    /// Reloads the affected list after a write with no one-time credential.
    pub(crate) fn save_settings<M: Method>(&mut self, method: M) {
        self.settings_call(method, |app, _| app.settings_saved(None));
    }

    /// Runs an admin data request through its registered action path for the current visit.
    pub(crate) fn data_call<M: crate::actions::data::DataRequest>(
        &mut self,
        request: M,
        done: impl FnOnce(&mut App, M::Output) + Send + 'static,
    ) {
        let Some(id) = self.begin_settings() else { return };
        crate::actions::data::dispatch_request(self, request, crate::actions::ReadTarget::Window, move |app, answer| {
            app.finish_data_call(id, answer, done);
        });
    }

    /// Reloads the active admin data section after a write through its registered action path.
    pub(crate) fn save_data<M: crate::actions::data::DataRequest>(&mut self, request: M) {
        self.data_call(request, |app, _| app.settings_saved(None));
    }

    /// Applies one foreground admin data answer only while its settings visit is still current.
    pub(crate) fn finish_data_call<T>(&mut self, id: Uuid, answer: Result<T, rivet_core::ApiError>, done: impl FnOnce(&mut App, T)) {
        let Some(page) = self.current_settings(id) else { return };
        page.busy = false;
        match answer {
            Ok(output) => done(self, output),
            Err(error) => page.fail_data_request(error),
        }
    }

    /// Drops the old form before displaying the one-time result.
    fn settings_saved(&mut self, reveal: Option<Reveal>) {
        let Some(page) = &self.workspace_settings else { return };
        let section = page.section;
        self.select_settings(section);
        if let Some(page) = &mut self.workspace_settings {
            page.reveal = reveal;
        }
        self.toast("Changes saved.");
    }

    /// Saves the name, the icon and the rules through the same path as the action.
    fn save_general(&mut self, request: UpdateSettings) {
        let Some(id) = self.begin_settings() else { return };
        dispatch_update_settings(self, request, ReadTarget::Window, move |app, answer| {
            app.finish_data_call(id, answer, |app, _| app.settings_saved(None));
        });
    }

    /// Confirms a change to the workspace's identity or who can join.
    pub(crate) fn ask_general(&mut self) {
        let Some(page) = &mut self.workspace_settings else { return };
        let g = &page.general;
        let ws = &g.original;
        let domains = words(&g.domains);
        let request = UpdateSettings {
            name: (g.name.text != ws.name).then(|| g.name.text.trim().to_owned()),
            icon_file: g.icon.clone(),
            create_channels: (g.channels != ws.settings.create_channels).then_some(g.channels),
            invite_members: (g.invitations != ws.settings.invite_members).then_some(g.invitations),
            allowed_domains: (domains != ws.settings.allowed_domains).then_some(domains),
            local_agents: (g.local_agents != ws.settings.local_agents).then_some(g.local_agents),
            ..Default::default()
        };
        page.ask(
            format!("Update {}?", ws.name),
            "People with a verified email at an allowed domain can join without an invite.",
            "Save changes",
            "settings-save",
            move |app| app.save_general(request),
        );
    }
}

/// Accepts lists pasted with commas, spaces or newlines.
fn words(edit: &TextEdit) -> Vec<String> {
    edit.text.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|word| !word.is_empty()).map(str::to_owned).collect()
}
