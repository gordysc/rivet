//! Safe navigation for external and in-app `rivet://` links.
//!
//! Links arrive from untrusted places (browsers, emails, other apps, or pasted messages), so every
//! link passes through [`DesktopLink::parse`] and performs **navigation only**:
//! - Never sends a message, joins a channel, changes a setting, or contacts an unknown server.
//! - If a link names a workspace where the person is not signed in, says so plainly.
//! - If a link arrives during a cold start before startup loading finishes, queues it until the
//!   session settles.
//! - If a dialog or modal is open, closes it cleanly before showing the destination.

use rivet_core::links::{MessageLink, RivetLink};
use rivet_core::{ChannelId, EventSeq, MemberId, MessageId};
use rune::Tx;

use crate::app::App;
use crate::link::DesktopLink;

impl App {
    /// Handles a raw `rivet://` URL received from the OS, another copy of Rivet, or message text.
    ///
    /// Never logs the raw URL string. Invalid links show a plain error notice without acting.
    pub fn open_external_url(&mut self, raw: &str, tx: &mut Tx) {
        self.notifications.bring_to_front(None);
        self.open_external_url_opt(raw, Some(tx));
    }

    /// Same as [`Self::open_external_url`] when no active Rune [`Tx`] is available (for example
    /// during startup or headless unit tests).
    pub fn open_external_url_opt(&mut self, raw: &str, tx: Option<&mut Tx>) {
        let Some(link) = DesktopLink::parse(raw) else {
            self.toast_error("That Rivet link isn't valid.");
            return;
        };
        self.open_desktop_link(link, tx);
    }

    /// An invitation only prepares the join form, even when the person is already signed in.
    pub(crate) fn open_desktop_link(&mut self, link: DesktopLink, tx: Option<&mut Tx>) {
        match link {
            DesktopLink::Workspace(link) => self.open_rivet_link_opt(link, tx),
            DesktopLink::Invite(invite) => self.open_join_form(invite),
        }
    }

    /// Navigates safely to a parsed [`RivetLink`], queueing it if startup or a workspace switch is
    /// still in progress.
    pub fn open_rivet_link(&mut self, link: RivetLink, tx: &mut Tx) {
        self.open_rivet_link_opt(link, Some(tx));
    }

    /// Shared implementation of [`Self::open_rivet_link`] that works with or without a [`Tx`].
    pub fn open_rivet_link_opt(&mut self, link: RivetLink, tx: Option<&mut Tx>) {
        // Hold the link while cold-start loading or an in-flight workspace boot is running.
        if !self.saved_loaded || (self.home.is_none() && (self.sign_in.busy || self.switching.is_some())) {
            self.pending_link = Some(link);
            return;
        }
        // A later link supersedes any destination still waiting for the account or editor.
        if self.pending_link.take().is_some() {
            self.cancel_switch();
        }
        self.apply_rivet_link(link, tx);
    }

    /// Stops a link from replacing the workspace if the person starts an edit during loading.
    pub(crate) fn pause_link_for_edit(&mut self) {
        if self.pending_link.is_some() && self.cancel_switch() {
            // Both cache and network callbacks check the switch number before replacing Home.
            self.toast("Rivet will open the link when you finish editing.");
        }
    }

    /// Finishes any queued [`Self::pending_link`] once a workspace finishes loading or startup
    /// settles in the signed-out state.
    pub(crate) fn resolve_pending_link(&mut self, tx: Option<&mut Tx>) {
        let Some(link) = self.pending_link else { return };
        if !self.saved_loaded || (self.home.is_none() && (self.sign_in.busy || self.switching.is_some())) {
            return;
        }
        if self.home.as_ref().is_some_and(|home| home.editing.is_some()) {
            return;
        }
        // If we are still booting the target workspace, keep waiting until `show` lands.
        if self.switching.is_some() && self.home.as_ref().is_none_or(|home| home.store.workspace().id != link.workspace()) {
            return;
        }
        self.pending_link = None;
        self.apply_rivet_link(link, tx);
    }

    /// Returns the workspace targeted by a queued cold-start link when it belongs to `self.workspaces`,
    /// so initial sign-in opens that workspace directly instead of `last_workspace`.
    pub(crate) fn pending_link_workspace(&self) -> Option<rivet_core::WorkspaceId> {
        let target = self.pending_link?.workspace();
        self.workspaces.iter().any(|entry| entry.workspace.id == target).then_some(target)
    }

    /// Closes open pages, dialogs, and transient popovers so a navigated link is immediately
    /// visible on screen instead of hidden behind them.
    ///
    /// Keeps a message edit that is in progress: a link can arrive from outside Rivet at any time,
    /// so it must never throw away what the person is writing.
    fn close_overlays_for_link(&mut self, tx: Option<&mut Tx>) {
        self.confirm = None;
        self.close_invite();
        self.close_preferences();
        self.workspace_menu = false;
        self.close_workspace_pages();
        if let Some(home) = &mut self.home {
            home.activity.close();
            home.threads_page.close();
            home.later.open = false;
            home.later.close_top_dialog();
            home.later.close_schedule_menu();
            home.sidebar.dialog = None;
            home.sidebar.menu = None;
            home.groups.manager = None;
            home.groups.card = None;
            home.apps.clear_secrets();
            home.apps.manager = None;
            home.emoji_manager.open = false;
            home.emoji_manager.session_id += 1;
            home.emoji_manager.renaming = None;
            home.emoji_picker = None;
            home.message_menu = None;
        }
        if let Some(tx) = tx {
            let _ = tx;
        }
    }

    /// Executes safe read-only navigation for `link` once startup has settled.
    fn apply_rivet_link(&mut self, link: RivetLink, tx: Option<&mut Tx>) {
        if self.canvases.dirty() && !self.leave_canvas_tx(move |s, tx| s.apply_rivet_link(link, Some(tx))) {
            return;
        }
        // Signed out: never contact a server; tell the person plainly.
        if self.account.is_none() && self.home.is_none() {
            self.close_overlays_for_link(tx);
            let msg = "Sign in to open that link.";
            self.sign_in.error = Some(msg.to_owned());
            self.toast_error(msg);
            return;
        }

        let target_ws = link.workspace();
        let current_ws = self.home.as_ref().map(|home| home.store.workspace().id);
        if let Some(home) = &self.home
            && home.editing.is_some()
        {
            // Reopening even the same channel resets its editor. Reveal it in place instead.
            let already_open = current_ws == Some(target_ws)
                && (matches!(link, RivetLink::Workspace { .. })
                    || matches!(link, RivetLink::Channel { channel, .. }
                        if home.transcript.place().is_some_and(|place| place.channel == channel)));
            self.close_overlays_for_link(tx);
            if !already_open {
                self.pending_link = Some(link);
                self.toast("Rivet will open the link when you finish editing.");
            }
            return;
        }
        if current_ws != Some(target_ws) {
            // The gateway may come online before accounts.me returns the other workspaces.
            if current_ws.is_some() && self.workspaces.is_empty() {
                self.pending_link = Some(link);
                return;
            }
            if self.workspaces.iter().any(|entry| entry.workspace.id == target_ws) {
                self.close_overlays_for_link(tx);
                self.pending_link = Some(link);
                self.open_workspace(target_ws);
            } else {
                // Workspace is not among the signed-in workspaces: never contact any server.
                self.toast_error("You aren't signed in to that workspace.");
            }
            return;
        }

        // Target workspace is open right now: dismiss blocking dialogs and navigate safely.
        self.close_overlays_for_link(None);
        match link {
            RivetLink::Workspace { .. } => {
                // Already in the target workspace with overlays dismissed.
                self.changed();
            }
            RivetLink::Channel { channel, .. } => {
                // Never call `open_channel` for an unjoined channel because that would auto-join.
                let joined = self.home.as_ref().is_some_and(|home| home.store.channel(channel).is_some());
                if !joined {
                    self.toast_error("Join that channel first to open that link.");
                    return;
                }
                self.open_channel(channel);
            }
            RivetLink::Message(msg_link) => {
                // `open_message_link_opt` checks membership/preview and never auto-joins.
                self.open_message_link_opt(msg_link, tx);
            }
            RivetLink::Thread { workspace, channel, root, seq } => {
                let joined = self.home.as_ref().is_some_and(|home| home.store.channel(channel).is_some());
                if !joined {
                    self.toast_error("Join that channel first to open that thread.");
                    return;
                }
                // Open the channel and jump to the root message if needed, then open its thread pane.
                self.open_channel(channel);
                let has_root = self.home.as_ref().is_some_and(|home| home.store.find_message(channel, None, root).is_some());
                if has_root || seq.is_none() {
                    self.open_thread(root);
                } else {
                    self.open_message_link_opt(MessageLink { workspace, channel, message: root, thread: Some(root), seq }, tx);
                }
            }
            RivetLink::Member { member, .. } => {
                let exists = self.home.as_ref().is_some_and(|home| home.store.member(member).is_some());
                if !exists {
                    self.toast_error("That person couldn't be found in this workspace.");
                    return;
                }
                self.open_profile(member);
            }
        }
    }

    /// Copies a canonical `rivet://` link for the open workspace into the clipboard.
    pub fn copy_workspace_link(&mut self, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let url = RivetLink::Workspace { workspace: home.store.workspace().id }.to_url_string();
        tx.copy(&url);
        self.toast("Workspace link copied.");
    }

    /// Copies a canonical `rivet://` link for `channel` into the clipboard.
    pub fn copy_channel_link(&mut self, channel: ChannelId, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let url = RivetLink::Channel { workspace: home.store.workspace().id, channel }.to_url_string();
        tx.copy(&url);
        self.toast("Channel link copied.");
    }

    /// Copies a canonical `rivet://` link for `member` into the clipboard.
    pub fn copy_member_link(&mut self, member: MemberId, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let url = RivetLink::Member { workspace: home.store.workspace().id, member }.to_url_string();
        tx.copy(&url);
        self.toast("Profile link copied.");
    }

    /// Copies a canonical `rivet://` link for a thread rooted at `root` into the clipboard.
    pub fn copy_thread_link(&mut self, channel: ChannelId, root: MessageId, seq: Option<EventSeq>, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let url = RivetLink::Thread { workspace: home.store.workspace().id, channel, root, seq }.to_url_string();
        tx.copy(&url);
        self.toast("Thread link copied.");
    }
}
