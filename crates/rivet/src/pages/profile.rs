//! People's profiles, hover cards, status editor, profile editor, and the reader's own menu.
//!
//! Opens member profiles in the right-hand pane beside a conversation, displays a hover card over
//! author avatars, author names, and `@` mentions, and lets the reader edit their own profile,
//! set a status, pause notifications, or toggle manual away from their own avatar menu.

use jiff::civil::Time;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_client::store::{MemberPatch, PendingId};
use rivet_core::member::{
    DndSchedule, MAX_DISPLAY_NAME, MAX_FULL_NAME, MAX_PHONE, MAX_PRONOUNS, MAX_TITLE, Member, SetDnd, Status, Update, UpdateProfile,
    Weekday,
};
use rivet_core::presence;
use rivet_core::search::AuthorFilter;
use rivet_core::workspace::Role;
use rivet_core::{MemberId, WorkspaceId};
use rune::{Align, El, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::toolbar_height;
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, ControlSize, Dialog, HoverCard, IconButton, IconButtonVariant, Kit, Menu,
    MenuEntry, MenuItem, Placement, TextInput,
};

use crate::app::{App, Home};
use crate::icons;
use crate::pages::{status as status_page, transcript};
use crate::preferences::Density;
use crate::shortcuts::{self, ShortcutId};
pub use crate::status::{ClearAfter, ScheduledStatusesState, StartAt, StatusDialog, StatusTab};
use crate::theme;
use crate::ui::when::WhenState;
use crate::ui::{Ui, avatar, dialogs, emoji, time, widgets};

/// Element key focused when the profile editor dialog opens.
const PROFILE_FIRST_FIELD: &str = "profile-field-display-name";
/// Delay before closing a hover card after the pointer leaves its trigger, in seconds.
const HOVER_CLOSE_DELAY_SECS: i64 = 1;

/// Computes 9:00 AM tomorrow in `zone` for "Pause notifications until tomorrow".
#[must_use]
pub(crate) fn tomorrow_morning(now: Timestamp, zone: &TimeZone) -> Timestamp {
    let fallback = now.saturating_add(SignedDuration::from_hours(12)).unwrap_or(Timestamp::MAX);
    let Ok(tomorrow) = zone.to_datetime(now).date().tomorrow() else { return fallback };
    let dt = tomorrow.to_datetime(Time::constant(9, 0, 0, 0));
    zone.to_ambiguous_timestamp(dt).compatible().unwrap_or(fallback)
}

/// Where an open member hover card anchors itself.
#[derive(Clone, Debug, PartialEq)]
pub enum HoverAnchor {
    /// Anchored to an element with this key (used by author avatars and names).
    Key(String),
    /// Anchored to a window-space rect `[x, y, w, h]` (used by inline `@` mention links).
    Rect([f32; 4]),
}

/// Live state for a floating member hover card.
#[derive(Clone, Debug)]
pub struct HoverCardState {
    /// Member whose summary is shown.
    pub member: MemberId,
    /// Element key or window rectangle to position the card against.
    pub anchor: HoverAnchor,
    /// Whether the pointer is currently over the trigger element.
    pub over_trigger: bool,
    /// Whether the pointer is currently over the hover card surface itself.
    pub over_card: bool,
    /// Clock instant at which an unhovered card should close, if scheduled.
    pub close_at: Option<Timestamp>,
}

/// Form state for the "Edit profile" dialog.
#[derive(Clone, Debug, Default)]
pub struct EditProfileDialog {
    /// Editable display name.
    pub display_name: TextEdit,
    /// Editable full name.
    pub full_name: TextEdit,
    /// Editable job title.
    pub title: TextEdit,
    /// Editable pronouns.
    pub pronouns: TextEdit,
    /// Editable phone number.
    pub phone: TextEdit,
    /// Editable IANA time zone name.
    pub time_zone: TextEdit,
    /// Validation error shown inside the dialog.
    pub error: Option<String>,
}

/// All UI state owned by the profile, hover card, self menu, and profile/status dialogs.
#[derive(Clone, Debug, Default)]
pub struct ProfileUi {
    /// Member currently displayed in the right-hand profile pane, if any.
    pub open: Option<MemberId>,
    /// Whether the reader's own avatar menu in the toolbar is open.
    pub self_menu: bool,
    /// Whether the "Pause notifications" submenu inside the self menu is open.
    pub dnd_submenu: bool,
    /// Active member hover card, if any.
    pub hover: Option<HoverCardState>,
    /// Open "Set a status" dialog, if any.
    pub status_dialog: Option<StatusDialog>,
    /// Open "Edit profile" dialog, if any.
    pub edit_dialog: Option<EditProfileDialog>,
    /// Element key to refocus when a profile or status dialog closes.
    pub dialog_return_focus: Option<&'static str>,
    /// Loading state, optimistic overlays, and stale-answer guards for scheduled statuses.
    pub scheduled: ScheduledStatusesState,
    /// Fallback date-time state if a date or time handler fires after the status dialog closes.
    pub(crate) stray_dt: WhenState,
}

impl ProfileUi {
    /// Whether a modal profile or status dialog is open.
    #[must_use]
    pub fn has_dialog(&self) -> bool {
        self.status_dialog.is_some() || self.edit_dialog.is_some()
    }

    /// Whether a member hover card is currently open.
    #[must_use]
    pub fn has_hover_card(&self) -> bool {
        self.hover.is_some()
    }

    /// Closes the hover card immediately.
    pub fn close_hover_card(&mut self) {
        self.hover = None;
    }

    /// Closes the self menu and its submenu.
    pub fn close_self_menu(&mut self) {
        self.self_menu = false;
        self.dnd_submenu = false;
    }

    /// Closes the topmost inner layer inside the status dialog (date picker popover,
    /// inline cancel confirmation, or scheduled-status edit view) and returns focus to its trigger.
    ///
    /// Returns `true` when an inner layer consumed Escape.
    pub fn close_inner_escape(&mut self, tx: &mut Tx) -> bool {
        self.status_dialog.as_mut().is_some_and(|dialog| dialog.close_inner_escape(tx))
    }

    /// Closes whichever profile or status dialog is open and returns keyboard focus to its trigger.
    ///
    /// Returns `true` when a dialog closed.
    pub fn close_dialogs(&mut self, tx: &mut Tx) -> bool {
        let closed = self.status_dialog.take().is_some() || self.edit_dialog.take().is_some();
        if closed {
            let target = self.dialog_return_focus.take().unwrap_or("self-menu-trigger");
            tx.focus(target, false);
        }
        closed
    }

    /// Expires a hover card whose pointer-leave grace period has elapsed at `now`.
    pub fn tick(&mut self, now: Timestamp) {
        if let Some(hover) = &self.hover
            && !hover.over_trigger
            && !hover.over_card
            && hover.close_at.is_some_and(|at| now >= at)
        {
            self.hover = None;
        }
    }

    /// Clears references to `member` when a guest loses visibility of them.
    pub fn forget_member(&mut self, member: MemberId) {
        if self.open == Some(member) {
            self.open = None;
        }
        if self.hover.as_ref().is_some_and(|h| h.member == member) {
            self.hover = None;
        }
    }

    /// Clears all open profile panes, menus, hover cards, and dialogs when leaving a workspace.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Opens the hover card for `member` anchored to `anchor`, for snapshots and tests.
    pub fn show_hover_card(&mut self, member: MemberId, anchor: HoverAnchor) {
        self.hover = Some(HoverCardState { member, anchor, over_trigger: true, over_card: false, close_at: None });
    }
}

impl App {
    /// Opens `member`'s profile in the right-hand pane, replacing any open thread.
    pub fn open_profile(&mut self, member: MemberId) {
        let over_utility = self.showing_utility_page();
        let Some(home) = &mut self.home else { return };
        if home.store.member(member).is_none() {
            return;
        }
        let is_me = member == home.store.me().id;
        home.thread = None;
        home.message_menu = None;
        home.emoji_picker = None;
        home.groups.card = None;
        self.profile.hover = None;
        self.profile.close_self_menu();
        self.profile.open = Some(member);
        self.inspector_over_utility = over_utility;
        self.pane.set_open(true);
        if is_me {
            self.ensure_scheduled_statuses_loaded();
        }
        self.changed();
    }

    /// Closes the right-hand profile pane and returns focus to the channel composer.
    pub fn close_profile(&mut self) {
        self.profile.open = None;
        self.inspector_over_utility = false;
        if !self.showing_utility_page()
            && let Some(home) = &mut self.home
            && let Some(place) = home.transcript.place()
        {
            home.focus(place);
        }
        self.changed();
    }

    /// Closes the right-hand profile pane and returns keyboard focus to the active page or conversation.
    pub fn close_profile_with_focus(&mut self, tx: &mut Tx) {
        let place = self.home.as_ref().and_then(|home| home.transcript.place());
        self.close_profile();
        if self.search.is_page() {
            tx.focus_when_shown(crate::pages::search::INPUT_KEY, false);
        } else if self.directory.open {
            tx.focus_when_shown(crate::pages::directory::INPUT_KEY, false);
        } else if self.browser.is_page() {
            tx.focus_when_shown(crate::pages::browse::FIRST_FIELD, false);
        } else if let Some(place) = place {
            tx.focus(transcript::focus_key(place), false);
        }
    }

    /// Optimistically sets whether the reader appears away on all devices, undoing it on refusal.
    pub fn set_away(&mut self, away: bool) {
        self.profile.close_self_menu();
        let Some(home) = &mut self.home else { return };
        let workspace = home.store.workspace().id;
        let pending_id = home.store.begin_away(away);
        self.backend.call(presence::Set { away }, move |app, answer| {
            if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                return;
            }
            match answer {
                Ok(_) => {
                    if let Some(home) = &mut app.home {
                        home.store.finish_away(pending_id);
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.fail_pending(pending_id);
                    }
                    app.toast_error(error.message);
                }
            }
        });
        self.changed();
    }

    /// Optimistically updates the reader's ad-hoc notification pause via `members.setDnd`,
    /// rolling back with an error toast if the server refuses.
    pub fn set_dnd_pause(&mut self, pause_until: Update<Timestamp>) {
        self.profile.close_self_menu();
        self.notifications.custom_pause_open = false;
        self.notifications.custom_pause_error = None;
        let Some(home) = &mut self.home else { return };
        let next_pause = match &pause_until {
            Update::Keep => return,
            Update::Clear => None,
            Update::Set(until) => Some(*until),
        };
        let workspace = home.store.workspace().id;
        let me = home.store.me().id;
        let Some(pending_id) = home.store.begin_member_update(me, MemberPatch { paused_until: Some(next_pause), ..MemberPatch::default() })
        else {
            return;
        };
        self.backend.call(SetDnd { pause_until, schedule: Update::Keep }, move |app, answer| {
            apply_member_answer(app, workspace, pending_id, answer);
        });
        self.changed();
    }

    /// Opens the "Edit profile" dialog pre-filled with the reader's current profile fields.
    pub fn open_edit_profile(&mut self, tx: &mut Tx) {
        self.profile.close_self_menu();
        let Some(home) = &mut self.home else { return };
        home.attach.drop_hover = None;
        let me = home.store.me();
        self.profile.edit_dialog = Some(EditProfileDialog {
            display_name: TextEdit::new(me.display_name.clone()),
            full_name: TextEdit::new(me.full_name.clone()),
            title: TextEdit::new(me.title.clone()),
            pronouns: TextEdit::new(me.pronouns.clone()),
            phone: TextEdit::new(me.phone.clone()),
            time_zone: TextEdit::new(me.time_zone.clone().unwrap_or_default()),
            error: None,
        });
        tx.focus_when_shown(PROFILE_FIRST_FIELD, false);
    }

    /// Opens the "Edit profile" dialog from the reader's profile pane, with the field keyed `field`
    /// ready for typing.
    fn edit_profile_from_pane(&mut self, field: &'static str, tx: &mut Tx) {
        self.open_edit_profile(tx);
        tx.focus_when_shown(field, false);
        // A row that adds a fact is gone once it's saved, so focus always returns to the button.
        self.profile.dialog_return_focus = Some("profile-edit");
    }

    /// Validates and saves edits from [`ProfileUi::edit_dialog`] via `members.updateProfile`.
    pub fn save_profile(&mut self) {
        let Some(dialog) = &mut self.profile.edit_dialog else { return };
        let display_name = dialog.display_name.text.trim().to_owned();
        let full_name = dialog.full_name.text.trim().to_owned();
        let title = dialog.title.text.trim().to_owned();
        let pronouns = dialog.pronouns.text.trim().to_owned();
        let phone = dialog.phone.text.trim().to_owned();
        let raw_tz = dialog.time_zone.text.trim().to_owned();

        if let Some(problem) = validate_profile(&display_name, &full_name, &title, &pronouns, &phone, &raw_tz) {
            dialog.error = Some(problem);
            return;
        }
        let canonical_tz =
            if raw_tz.is_empty() { None } else { TimeZone::get(&raw_tz).ok().and_then(|tz| tz.iana_name().map(str::to_owned)) };

        let Some(home) = &mut self.home else { return };
        let current = home.store.me().clone();
        let request = UpdateProfile {
            member: None,
            display_name: (display_name != current.display_name).then_some(display_name.clone()),
            full_name: (full_name != current.full_name).then_some(full_name.clone()),
            title: (title != current.title).then_some(title.clone()),
            pronouns: (pronouns != current.pronouns).then_some(pronouns.clone()),
            phone: (phone != current.phone).then_some(phone.clone()),
            time_zone: (canonical_tz != current.time_zone).then_some(canonical_tz.clone().unwrap_or_default()),
        };
        if request.display_name.is_none()
            && request.full_name.is_none()
            && request.title.is_none()
            && request.pronouns.is_none()
            && request.phone.is_none()
            && request.time_zone.is_none()
        {
            self.profile.edit_dialog = None;
            return;
        }
        let patch = MemberPatch {
            display_name: request.display_name.clone(),
            full_name: request.full_name.clone(),
            title: request.title.clone(),
            pronouns: request.pronouns.clone(),
            phone: request.phone.clone(),
            time_zone: request.time_zone.as_ref().map(|_| canonical_tz),
            ..MemberPatch::default()
        };
        let workspace = home.store.workspace().id;
        let Some(pending_id) = home.store.begin_member_update(current.id, patch) else { return };
        self.profile.edit_dialog = None;
        self.backend.call(request, move |app, answer| {
            apply_member_answer(app, workspace, pending_id, answer);
        });
        self.changed();
    }
}

/// Validates profile fields before sending `members.updateProfile`.
fn validate_profile(display_name: &str, full_name: &str, title: &str, pronouns: &str, phone: &str, tz: &str) -> Option<String> {
    if display_name.is_empty() {
        return Some("Enter a display name.".into());
    }
    if display_name.chars().count() > MAX_DISPLAY_NAME {
        return Some(format!("Display name can be up to {MAX_DISPLAY_NAME} characters."));
    }
    if full_name.is_empty() {
        return Some("Enter a full name.".into());
    }
    if full_name.chars().count() > MAX_FULL_NAME {
        return Some(format!("Full name can be up to {MAX_FULL_NAME} characters."));
    }
    if title.chars().count() > MAX_TITLE {
        return Some(format!("Title can be up to {MAX_TITLE} characters."));
    }
    if pronouns.chars().count() > MAX_PRONOUNS {
        return Some(format!("Pronouns can be up to {MAX_PRONOUNS} characters."));
    }
    if phone.chars().count() > MAX_PHONE {
        return Some(format!("Phone number can be up to {MAX_PHONE} characters."));
    }
    for (label, val) in
        [("Display name", display_name), ("Full name", full_name), ("Title", title), ("Pronouns", pronouns), ("Phone", phone)]
    {
        if val.chars().any(char::is_control) {
            return Some(format!("{label} must be one line."));
        }
    }
    if !tz.is_empty() && !TimeZone::get(tz).is_ok_and(|z| z.iana_name().is_some()) {
        return Some("Use an IANA time zone name, such as America/New_York.".into());
    }
    None
}

/// Settles an optimistic member mutation via [`rivet_client::store::Store::finish_member_update`]
/// on success or [`rivet_client::store::Store::fail_pending`] with an error notice on refusal.
pub(crate) fn apply_member_answer(
    app: &mut App,
    workspace: WorkspaceId,
    pending_id: PendingId,
    answer: Result<Member, rivet_core::ApiError>,
) {
    if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
        return;
    }
    match answer {
        Ok(member) => {
            if let Some(home) = &mut app.home {
                home.store.finish_member_update(pending_id, member);
            }
        }
        Err(error) => {
            if let Some(home) = &mut app.home {
                home.store.fail_pending(pending_id);
            }
            app.toast_error(error.message);
        }
    }
}

/// Whether a message menu, emoji picker, or sidebar overlay is open, which suppresses hover cards.
fn message_overlay_open(app: &App) -> bool {
    app.home.as_ref().is_some_and(|home| {
        home.message_menu.is_some() || home.emoji_picker.is_some() || home.sidebar.dialog.is_some() || home.sidebar.menu.is_some()
    })
}

/// Records pointer hover enter/leave on a keyed member trigger (avatar or name).
fn trigger_hover(app: &mut App, member: MemberId, anchor_key: &str, inside: bool) {
    if inside {
        if message_overlay_open(app) {
            return;
        }
        if app.home.as_ref().is_some_and(|home| home.store.member(member).is_some()) {
            app.profile.hover = Some(HoverCardState {
                member,
                anchor: HoverAnchor::Key(anchor_key.to_owned()),
                over_trigger: true,
                over_card: false,
                close_at: None,
            });
        }
    } else if let Some(hover) = &mut app.profile.hover
        && matches!(&hover.anchor, HoverAnchor::Key(k) if k == anchor_key)
    {
        hover.over_trigger = false;
        if !hover.over_card {
            hover.close_at = Some(app.now.saturating_add(SignedDuration::from_secs(HOVER_CLOSE_DELAY_SECS)).unwrap_or(Timestamp::MAX));
        }
    }
}

/// Handles pointer hover enter/leave on an inline `@` mention link inside message markup.
pub fn mention_hover(app: &mut App, member: Option<MemberId>, rect: Option<[f32; 4]>) {
    match (member, rect) {
        (Some(id), Some(rect)) => {
            if message_overlay_open(app) {
                return;
            }
            if app.home.as_ref().is_some_and(|home| home.store.member(id).is_some()) {
                app.profile.hover = Some(HoverCardState {
                    member: id,
                    anchor: HoverAnchor::Rect(rect),
                    over_trigger: true,
                    over_card: false,
                    close_at: None,
                });
            }
        }
        _ => {
            if let Some(hover) = &mut app.profile.hover
                && matches!(hover.anchor, HoverAnchor::Rect(_))
            {
                hover.over_trigger = false;
                if !hover.over_card {
                    hover.close_at =
                        Some(app.now.saturating_add(SignedDuration::from_secs(HOVER_CLOSE_DELAY_SECS)).unwrap_or(Timestamp::MAX));
                }
            }
        }
    }
}

/// Clickable, hover-card-enabled author avatar for a message row.
pub fn author_avatar(home: &Home, k: &Kit, author: MemberId, size: f32, anchor_key: String) -> El {
    let face = match home.store.member(author) {
        Some(member) => {
            let tile = avatar::member(k, member, size);
            if member.deactivated { tile.opacity(0.5) } else { tile }
        }
        None => avatar::tile(k, author.0, "?", size),
    };
    let label = format!("View {}'s profile", home.member_name(author));
    let hover_key = anchor_key.clone();
    row()
        .key(anchor_key)
        .size(size, size)
        .radius((size * 0.24).round())
        .role("button")
        .label(label)
        .on_press(move |s: &mut App| s.open_profile(author))
        .on_hover_change(move |s: &mut App, inside, _| trigger_hover(s, author, &hover_key, inside))
        .child(face)
}

/// Clickable, hover-card-enabled author name for a message row.
pub fn author_name(home: &Home, k: &Kit, author: MemberId, compact: bool, anchor_key: String) -> El {
    let name = home.member_name(author).to_owned();
    let member = home.store.member(author);
    let bot = member.is_some_and(|m| m.bot);
    let deactivated = member.is_some_and(|m| m.deactivated);
    let label = match (bot, deactivated) {
        (true, true) => format!("{name}, App (disabled), view profile"),
        (true, false) => format!("{name}, App, view profile"),
        (false, true) => format!("{name} (deactivated), view profile"),
        (false, false) => format!("{name}, view profile"),
    };
    let hover_key = anchor_key.clone();
    let size = if compact { 14.0 } else { 15.0 };
    let mut trigger = row()
        .key(anchor_key)
        .gap(5.0)
        .center_y()
        .min_w(0.0)
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .role("button")
        .label(label)
        .on_press(move |s: &mut App| s.open_profile(author))
        .on_hover_change(move |s: &mut App, inside, _| trigger_hover(s, author, &hover_key, inside))
        .child(
            text(name).font(k.text(TextStyle::new(size, 650.0))).color(if deactivated { k.c.text_muted } else { k.c.text_base }).truncate(),
        );
    if bot {
        trigger = trigger.child(widgets::app_badge(k));
    }
    if deactivated {
        trigger = trigger.child(Badge::new(if bot { "Disabled" } else { "Deactivated" }).variant(BadgeVariant::Subtle).build(k));
    }
    trigger
}

/// Draws the floating hover card for the currently hovered member into `ui.layer`.
pub fn hover_card(app: &App, ui: &mut Ui<'_>) {
    if message_overlay_open(app) {
        return;
    }
    let (Some(hover), Some(home)) = (&app.profile.hover, &app.home) else { return };
    let Some(member) = home.store.member(hover.member) else { return };
    let k = ui.k;
    let me = home.store.me().id;
    let is_me = member.id == me;
    let active = home.store.is_active(member.id);

    let card_width = (ui.width - 32.0).min(k.text_size(304.0).min(400.0));
    let mut card = HoverCard::new("member-hover-card")
        .open(true)
        .placement(Placement::BottomStart)
        .gutter(6.0)
        .width(card_width)
        .label(format!("{} profile card", member.display_name))
        .on_hover(|s: &mut App, inside| {
            if let Some(hover) = &mut s.profile.hover {
                hover.over_card = inside;
                if inside {
                    hover.close_at = None;
                } else if !hover.over_trigger {
                    s.profile.hover = None;
                }
            }
        })
        .on_escape(|s: &mut App, _| s.profile.close_hover_card());

    card = match &hover.anchor {
        HoverAnchor::Key(key) => card.anchor_key(key.clone()),
        HoverAnchor::Rect(rect) => card.anchor_rect(*rect),
    };

    let mut content = col().w_full().padding(12.0).gap(10.0);

    // Top identity row: avatar + display name + presence/role + subtitle.
    let face_size = k.text_size(48.0).min(64.0);
    let face = {
        let base = avatar::member(k, member, face_size);
        if member.deactivated { base.opacity(0.5) } else { base }
    };
    let mut name_line = row()
        .gap(6.0)
        .center_y()
        .min_w(0.0)
        .child(text(member.display_name.clone()).font(k.text(TextStyle::new(15.0, 650.0))).color(k.c.text_base).truncate());
    if member.bot {
        name_line = name_line.child(widgets::app_badge(k));
    } else if !member.deactivated {
        name_line = name_line.child(avatar::presence(k, active));
    }
    if let Some(badge) = role_badge(k, member) {
        name_line = name_line.child(badge);
    }

    let mut identity = col().grow(1.0).min_w(0.0).gap(2.0).child(name_line);
    if member.bot {
        let desc = bot_description(member);
        if !desc.is_empty() {
            identity = identity.child(text(desc.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap());
        }
    } else {
        let sub = full_name_and_pronouns(member);
        if !sub.is_empty() {
            identity = identity.child(text(sub).font(k.ty.text_small).color(k.c.text_muted).truncate());
        }
        if !member.title.is_empty() {
            identity = identity.child(text(member.title.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate());
        }
    }
    content = content.child(row().w_full().gap(12.0).items_start().child(face).child(identity));

    if !member.bot {
        // Active status line.
        if let Some(status) = member.active_status(app.now) {
            content = content.child(status_pill(app, home, k, status));
        }

        // Local time and DND summary.
        if let Some(tz) = member.time_zone.as_deref()
            && let Some((clock, diff)) = time::local_with_diff(app.now, tz, &app.zone)
        {
            content = content.child(
                row()
                    .gap(6.0)
                    .center_y()
                    .child(icon(&icons::CLOCK, 13.0).color(k.c.icon_muted))
                    .child(text(format!("{clock} local time · {diff}")).font(k.ty.text_small).color(k.c.text_muted).truncate()),
            );
        }
        if !member.deactivated && member.is_paused(app.now) {
            content = content.child(
                row()
                    .gap(6.0)
                    .center_y()
                    .child(icon(&icons::BELL_OFF, 13.0).color(k.c.icon_muted))
                    .child(text(paused_summary(member, app.now, &app.zone)).font(k.ty.text_small).color(k.c.text_muted).truncate()),
            );
        }
    }

    // Action buttons.
    let target = member.id;
    let copy_value = member.display_name.clone();
    let mut actions = row().w_full().gap(6.0).pt(2.0);
    if !is_me && !member.deactivated && !member.bot {
        actions = actions.child(
            Button::new("Message")
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| {
                    s.profile.close_hover_card();
                    s.open_direct(vec![target]);
                })
                .build(k)
                .key("hover-card-message"),
        );
    }
    actions = actions
        .child(
            Button::new("View profile")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.open_profile(target))
                .build(k)
                .key("hover-card-profile"),
        )
        .child(
            Button::new("Copy name")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    tx.copy(&copy_value);
                    s.profile.close_hover_card();
                    s.toast("Display name copied.");
                })
                .build(k)
                .key("hover-card-copy-name"),
        );
    content = content.child(actions);

    card.child(content).build_overlay(k, &mut ui.layer);
}

/// Space between a details row's edge and its content, so its hover colour has a margin.
///
/// The rest of the pane is inset by the same amount, which keeps every left edge in one line.
const ROW_INSET: f32 = 8.0;

/// Draws the right-hand profile pane when a member profile is open.
///
/// From top to bottom: who they are, what the reader can do, what they're up to, and the details.
/// The actions come before the status and any pause, so they stay put when one starts or ends.
pub fn pane(app: &App, home: &Home, ui: &Ui<'_>) -> Option<El> {
    let k = ui.k;
    let compact = ui.prefs.density == Density::Compact;
    let member_id = app.profile.open?;
    let member = home.store.member(member_id)?;
    let is_me = member.id == home.store.me().id;

    let head = row()
        .w_full()
        .h(toolbar_height(k))
        .pl(if compact { 14.0 } else { 20.0 })
        .pr(10.0)
        .gap(8.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(text("Profile").font(k.text(TextStyle::new(16.0, 650.0))).color(k.c.text_base).grow(1.0).min_w(0.0).role("heading"))
        .child(
            widgets::icon_button(k, &icons::CLOSE, "Close profile", |s: &mut App, tx: &mut Tx| s.close_profile_with_focus(tx))
                .key("close-profile")
                // Pressing F6 into the Profile landmark lands on a focusable control inside the pane.
                .landmark_entry(),
        );

    let tight = compact || (k.text_scale() > 1.25 && ui.height < 600.0);
    let mut top = col().w_full().px(ROW_INSET).gap(if tight { 10.0 } else { 16.0 }).child(hero(home, k, member, tight));

    if member.deactivated {
        let (title, description) = if member.bot {
            ("Disabled app", "This app is turned off. Its past messages remain visible.")
        } else {
            ("Deactivated account", "This person is no longer active in this workspace. Their past messages remain visible.")
        };
        top = top.child(Callout::warning().title(title).description(description).build(k).key("profile-deactivated"));
    }
    top = top.child(actions(home, k, member));
    if is_me {
        top = top.child(own_status(app, home, k, member));
        // Only the reader sees what they have scheduled. It's never shown on another profile.
        if let Some(next_scheduled) = status_page::profile_next_scheduled(app, k) {
            top = top.child(next_scheduled);
        }
    } else if !member.bot
        && let Some(status) = member.active_status(app.now)
    {
        top = top.child(status_pill(app, home, k, status).key("profile-status-card"));
    }
    // A status can pause notifications, so this too stays below the actions.
    if !member.bot && !member.deactivated && member.is_paused(app.now) {
        top = top.child(
            row()
                .key("profile-paused")
                .w_full()
                .gap(12.0)
                .center_y()
                .child(icon(&icons::BELL_OFF, k.text_size(16.0).min(22.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(paused_summary(member, app.now, &app.zone)).font(k.ty.ui).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0)),
        );
    }

    let pad = if tight { 14.0 } else { 20.0 };
    let body = col()
        .w_full()
        .px(pad - ROW_INSET)
        .py(pad)
        .gap(if tight { 8.0 } else { 14.0 })
        .child(top)
        .child(row().w_full().px(ROW_INSET).child(el().w_full().h(1.0).fill(k.c.border_weak)))
        .child(details(app, k, member, is_me));

    Some(
        col()
            .key("profile-pane")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(head)
            .child(widgets::scroll(k, "profile-scroll", body).grow(1.0).min_h(0.0)),
    )
}

/// Draws who `member` is: their face, name, job, and whether they're here.
///
/// It's centred like a contact card. When `tight`, the face sits beside the name instead, so the
/// actions stay in view in a short window.
fn hero(home: &Home, k: &Kit, member: &Member, tight: bool) -> El {
    let align = if tight { Align::Start } else { Align::Center };
    // A wrapping row or a column starts at the left unless told otherwise.
    let place = |line: El| if tight { line } else { line.justify_center() };

    let face = avatar::member(k, member, if tight { 56.0 } else { k.text_size(88.0).min(104.0) });
    let face = if member.deactivated { face.opacity(0.5) } else { face };

    let (headline, other_name) = profile_names(member);
    let mut name_row = place(row().w_full().gap(8.0).center_y().flex_wrap())
        .child(text(headline).key("profile-display-name").font(k.text(widgets::TITLE)).color(k.c.text_base).wrap().align(align));
    if member.bot {
        name_row = name_row.child(widgets::app_badge(k).key("profile-app-badge"));
    }
    if let Some(badge) = role_badge(k, member) {
        name_row = name_row.child(badge);
    }

    let muted = |line: String| text(line).font(k.ty.ui).color(k.c.text_muted).w_full().wrap().align(align);
    let mut identity = col().min_w(0.0).gap(4.0).child(name_row);
    if member.bot {
        let description = bot_description(member);
        if !description.is_empty() {
            identity = identity.child(muted(description.to_owned()).key("profile-bot-description"));
        }
    } else {
        if let Some(name) = other_name {
            identity = identity.child(muted(name).key("profile-full-name"));
        }
        let about = [member.title.as_str(), member.pronouns.as_str()];
        let about = about.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ");
        if !about.is_empty() {
            identity = identity.child(muted(about).key("profile-title"));
        }
    }

    if !member.bot && !member.deactivated {
        let active = home.store.is_active(member.id);
        identity = identity.child(
            place(row().w_full().pt(4.0).gap(7.0).center_y())
                .child(avatar::presence(k, active))
                .child(text(if active { "Active" } else { "Away" }).font(k.ty.ui_medium).color(k.c.text_base)),
        );
    }

    if tight {
        row().w_full().gap(12.0).items_start().child(face).child(identity.grow(1.0))
    } else {
        col().w_full().gap(12.0).items_center().child(face).child(identity.w_full())
    }
}

/// Draws what the reader can do: one wide button, then small ones that find messages and copy the
/// name.
///
/// Finding messages takes the wide button when there's nothing better to offer, such as for
/// someone who left.
fn actions(home: &Home, k: &Kit, member: &Member) -> El {
    let target = member.id;
    let is_me = target == home.store.me().id;
    let main = if member.bot {
        home.store.can_manage_apps().then(|| {
            wide_action(k, ButtonVariant::Neutral, "Manage apps", |s: &mut App, tx: &mut Tx| {
                s.open_apps_from(Some("profile-manage-apps".to_owned()), tx);
            })
            .key("profile-manage-apps")
        })
    } else if is_me {
        Some(
            wide_action(k, ButtonVariant::Neutral, "Edit profile", |s: &mut App, tx: &mut Tx| {
                s.edit_profile_from_pane(PROFILE_FIRST_FIELD, tx)
            })
            .key("profile-edit"),
        )
    } else if member.deactivated {
        None
    } else {
        Some(wide_action(k, ButtonVariant::Contrast, "Message", move |s: &mut App| s.open_direct(vec![target])).key("profile-message"))
    };

    let author = if is_me { AuthorFilter::Me } else { AuthorFilter::Member { name: member.display_name.clone() } };
    let query = author.to_string();
    // The closure runs on every press, so it clones the query and keeps its own for the next one.
    let find = move |s: &mut App, tx: &mut Tx| s.open_search_with_query(query.clone(), tx);

    let name = member.display_name.clone();
    let (copy_help, copied) =
        if member.bot { ("Copy app name", "App name copied.") } else { ("Copy display name", "Display name copied.") };
    let copy = small_action(k, &icons::COPY, copy_help, move |s: &mut App, tx: &mut Tx| {
        tx.copy(&name);
        s.toast(copied);
    })
    .key("profile-copy-name");

    let line = row().w_full().gap(8.0).center_y();
    let line = match main {
        Some(main) => {
            let help = if is_me { "Find your messages" } else { "Find their messages" };
            line.child(main).child(small_action(k, &icons::SEARCH, help, find).key("profile-find-messages"))
        }
        None => line.child(wide_action(k, ButtonVariant::Neutral, "Find messages", find).key("profile-find-messages")),
    };
    line.child(copy)
}

/// Builds the button that fills the line of actions.
fn wide_action<M>(k: &Kit, variant: ButtonVariant, label: &str, act: impl rune::IntoPressHandler<M>) -> El {
    Button::new(label).variant(variant).control_size(ControlSize::Large).on_press(act).build(k).grow(1.0)
}

/// Builds a square button, as tall as the wide one it sits beside, with `help` as its tooltip.
fn small_action<M>(k: &Kit, glyph: &'static rune::Icon, help: &str, act: impl rune::IntoPressHandler<M>) -> El {
    IconButton::new(glyph)
        .variant(IconButtonVariant::Neutral)
        .control_size(ControlSize::Large)
        .label(help)
        .help(help)
        .on_press(act)
        .build(k)
}

/// Draws the reader's own status as a field: press it to set or edit the status, or clear it with
/// the button at its end.
fn own_status(app: &App, home: &Home, k: &Kit, me: &Member) -> El {
    let status = me.active_status(app.now);
    let label = status.map_or_else(|| "Set a status".to_owned(), |status| format!("Edit status: {}", format_status_short(status)));
    let field = row()
        .key("profile-status")
        .grow(1.0)
        .min_w(0.0)
        .min_h(k.text_size(36.0))
        .px(10.0)
        .py(7.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .focusable(true)
        .role("button")
        .label(label)
        .on_press(|s: &mut App, tx: &mut Tx| {
            s.open_status_dialog(tx);
            s.profile.dialog_return_focus = Some("profile-status");
        });
    let card = row().key("profile-status-card").w_full().center_y().radius(k.radius.md).fill(k.c.layer_01).border(1.0, k.c.border_weak);

    let Some(status) = status else {
        return card.child(
            field
                .child(icon(&icons::SMILE, k.text_size(16.0).min(22.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text("Set a status").font(k.ty.ui).color(k.c.text_muted)),
        );
    };
    card.child(status_line(app, home, k, status, field)).child(
        row().pr(5.0).child(
            widgets::icon_button(k, &icons::CLOSE, "Clear status", |s: &mut App, tx: &mut Tx| {
                s.clear_status();
                // This button goes away with the status, so focus moves to the field beside it.
                tx.focus("profile-status", false);
            })
            .key("profile-clear-status"),
        ),
    )
}

/// Draws the facts about `member`, one on each line.
///
/// On the reader's own profile, each fact that's missing is a button that adds it. Nobody else
/// sees those.
fn details(app: &App, k: &Kit, member: &Member, is_me: bool) -> El {
    let joined = time::date_long(member.joined_at, &app.zone);
    let list = col().w_full().gap(2.0);
    if member.bot {
        return list.child(detail_row(k, &icons::BOT, "Type", "App".to_owned(), None).key("profile-bot-type")).child(detail_row(
            k,
            &icons::CALENDAR,
            "Added",
            joined,
            None,
        ));
    }

    let mut list = list;
    if is_me && member.title.is_empty() {
        list = list.child(add_row(k, "profile-add-title", "Add a title", "profile-field-title"));
    }
    if is_me && member.pronouns.is_empty() {
        list = list.child(add_row(k, "profile-add-pronouns", "Add pronouns", "profile-field-pronouns"));
    }
    if let Some(zone) = member.time_zone.as_deref()
        && let Some((clock, difference)) = time::local_with_diff(app.now, zone, &app.zone)
    {
        // Everyone knows how far they are from themselves.
        let value = if is_me { clock } else { format!("{clock} · {difference}") };
        list = list.child(detail_row(k, &icons::CLOCK, "Local time", value, Some(zone.replace('_', " "))));
    } else if is_me {
        list = list.child(add_row(k, "profile-add-time-zone", "Add a time zone", "profile-field-time-zone"));
    }
    if !member.phone.is_empty() {
        list = list.child(phone_row(k, member.phone.clone()));
    } else if is_me {
        list = list.child(add_row(k, "profile-add-phone", "Add a phone number", "profile-field-phone"));
    }
    if let Some(schedule) = &member.dnd_schedule {
        list = list.child(detail_row(k, &icons::BELL_OFF, "Quiet hours", format_schedule(schedule), None));
    }
    // The badge beside the name already says who is a guest, an admin or the owner.
    if let Some(at) = member.guest_expires_at {
        list = list.child(detail_row(k, &icons::USER, "Guest access", format!("Until {}", time::date_long(at, &app.zone)), None));
    }
    list.child(detail_row(k, &icons::CALENDAR, "Joined", joined, None))
}

/// Draws one labelled fact, with an optional `note` under it.
fn detail_row(k: &Kit, glyph: &'static rune::Icon, heading: &str, value: String, note: Option<String>) -> El {
    let mut right = detail_text(k, heading, text(value).selectable(true));
    if let Some(note) = note {
        right = right.child(text(note).font(k.ty.small).color(k.c.text_muted).wrap());
    }
    detail_frame(k, glyph).child(right)
}

/// Draws a phone number that copies itself when pressed.
fn phone_row(k: &Kit, phone: String) -> El {
    detail_frame(k, &icons::PHONE)
        .key("profile-phone")
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .focusable(true)
        .role("button")
        .label(format!("Copy phone number {phone}"))
        .child(detail_text(k, "Phone", text(phone.clone())))
        .child(icon(&icons::COPY, k.text_size(14.0).min(20.0)).color(k.c.icon_muted).a11y_hidden())
        .on_press(move |s: &mut App, tx: &mut Tx| {
            tx.copy(&phone);
            s.toast("Phone number copied.");
        })
}

/// Draws a quiet button that opens the profile editor at `field`, for a fact the reader hasn't
/// given.
fn add_row(k: &Kit, key: &'static str, label: &'static str, field: &'static str) -> El {
    detail_frame(k, &icons::PLUS)
        .key(key)
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .focusable(true)
        .role("button")
        .label(label)
        .child(text(label).font(k.ty.ui).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0))
        .on_press(move |s: &mut App, tx: &mut Tx| s.edit_profile_from_pane(field, tx))
}

/// Starts a details row with its icon. The caller adds what goes beside it.
fn detail_frame(k: &Kit, glyph: &'static rune::Icon) -> El {
    row()
        .w_full()
        .px(ROW_INSET)
        .py(6.0)
        .gap(12.0)
        .center_y()
        .child(icon(glyph, k.text_size(16.0).min(22.0)).color(k.c.icon_muted).a11y_hidden())
}

/// Stacks a small `heading` over `value`, filling the rest of a details row.
fn detail_text(k: &Kit, heading: &str, value: El) -> El {
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(1.0)
        .child(text(heading.to_owned()).font(k.ty.small).color(k.c.text_muted))
        .child(value.font(k.ty.ui).color(k.c.text_base).wrap())
}

/// Renders a member's active status card with emoji, note, and optional clear time.
fn status_pill(app: &App, home: &Home, k: &Kit, status: &Status) -> El {
    let card = row().w_full().px(10.0).py(8.0).gap(8.0).center_y().radius(k.radius.md).fill(k.c.layer_01).border(1.0, k.c.border_weak);
    status_line(app, home, k, status, card)
}

/// Adds a status's emoji, note, and optional clear time to `line`.
fn status_line(app: &App, home: &Home, k: &Kit, status: &Status, mut line: El) -> El {
    let code = status.emoji.trim().trim_matches(':');
    if !code.is_empty() {
        line = line.child(emoji::view(k, home, code, 16.0));
    }
    let mut info = col().grow(1.0).min_w(0.0).gap(1.0);
    if !status.text.is_empty() {
        info = info.child(text(status.text.clone()).font(k.ty.ui_medium).color(k.c.text_base).wrap());
    }
    if let Some(until) = status.until {
        let when = time::until(until, app.now, &app.zone);
        let label = when.strip_prefix("until ").map_or(when.clone(), |rest| format!("Until {rest}"));
        info = info.child(text(label).font(k.ty.small).color(k.c.text_muted));
    }
    line.child(info)
}

/// Draws the reader's own avatar button and account menu for the workspace toolbar.
pub fn self_menu(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let me = home.store.me();
    let away = home.store.away();
    let active = home.store.is_active(me.id) && !away;
    let paused = me.is_paused(app.now);
    let active_status = me.active_status(app.now);

    let mut trigger_label = format!("{}, {}", me.display_name, if active { "Active" } else { "Away" });
    if paused {
        trigger_label.push_str(", notifications paused");
    }
    trigger_label.push_str(", account menu");

    let self_avatar = k.text_size(26.0).min(34.0);
    let avatar_slot =
        row().size(self_avatar, self_avatar).center().child(avatar::member(k, me, self_avatar)).child(
            el().pin(None, None, Some(-2.0), Some(-2.0)).padding(1.5).radius(6.0).fill(k.c.bg_base).child(avatar::presence(k, active)),
        );

    let mut trigger = row()
        .key("self-menu-trigger")
        .h(k.text_size(32.0))
        .px(4.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .role("button")
        .label(trigger_label)
        .help("Profile, status and availability")
        .focusable(true)
        .on_press(|s: &mut App| {
            s.profile.self_menu = !s.profile.self_menu;
            if s.profile.self_menu {
                s.ensure_scheduled_statuses_loaded();
            } else {
                s.profile.dnd_submenu = false;
            }
        });
    if let Some(status) = active_status
        && !status.emoji.is_empty()
        // The toolbar has no room for the `:name:` that stands in for a picture that isn't loaded.
        && !matches!(emoji::resolve(home, &status.emoji, theme::tokens(k).reduced_motion), emoji::Resolved::Fallback(_))
    {
        trigger = trigger.child(emoji::view(k, home, &status.emoji, 14.0));
    }
    if paused {
        trigger = trigger.child(icon(&icons::BELL_OFF, k.text_size(13.0).min(18.0)).color(k.c.icon_muted).a11y_hidden());
    }
    trigger = trigger.child(avatar_slot);

    let header = row().w_full().px(10.0).py(8.0).gap(10.0).center_y().child(avatar::member(k, me, k.text_size(32.0).min(42.0))).child(
        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(1.0)
            .child(text(me.display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
            .child(
                row()
                    .gap(5.0)
                    .center_y()
                    .child(avatar::presence(k, active))
                    .child(text(if active { "Active" } else { "Away" }).font(k.ty.small).color(k.c.text_muted)),
            ),
    );

    let mut menu = Menu::new("self-menu")
        .label("Account and status")
        .trigger(trigger)
        .focus_return("self-menu-trigger")
        .open(app.profile.self_menu)
        .placement(Placement::BottomEnd)
        .min_width(k.text_size(256.0).min(360.0))
        .on_close(|s: &mut App| s.profile.close_self_menu())
        .custom(header)
        .separator();

    // Status item(s).
    let status_hint = shortcuts::hint(ShortcutId::SetStatus);
    if let Some(status) = active_status {
        let summary = format_status_short(status);
        menu = menu
            .item(MenuItem::new(summary).key("self-set-status").description("Edit status").shortcut(status_hint).on_select_tx(
                |s: &mut App, tx: &mut Tx| {
                    s.open_status_dialog(tx);
                    s.profile.dialog_return_focus = Some("self-menu-trigger");
                },
            ))
            .item(MenuItem::new("Clear status").key("self-clear-status").on_select(|s: &mut App| s.clear_status()));
    } else {
        menu = menu.item(MenuItem::new("Set a status…").key("self-set-status").icon(&icons::SMILE).shortcut(status_hint).on_select_tx(
            |s: &mut App, tx: &mut Tx| {
                s.open_status_dialog(tx);
                s.profile.dialog_return_focus = Some("self-menu-trigger");
            },
        ));
    }
    if let Some(next_scheduled) = status_page::self_menu_next_scheduled(app) {
        menu = menu.item(next_scheduled);
    }

    // Presence toggle (away / active).
    let away_label = if away { "Set yourself as active" } else { "Set yourself as away" };
    menu = menu.item(MenuItem::new(away_label).key("self-toggle-away").on_select(move |s: &mut App| s.set_away(!away)));

    // Pause / resume notifications (DND).
    if me.paused_until.is_some_and(|until| app.now < until) {
        let desc = me.paused_until.map(|until| time::until(until, app.now, &app.zone)).unwrap_or_default();
        menu = menu.item(
            MenuItem::new("Resume notifications")
                .key("self-resume-dnd")
                .icon(&icons::BELL)
                .description(desc)
                .on_select(|s: &mut App| s.set_dnd_pause(Update::Clear)),
        );
    }

    let pause_entries = vec![
        MenuEntry::item(MenuItem::new("For 30 minutes").key("dnd-30m").on_select(|s: &mut App| {
            if let Ok(until) = s.now.checked_add(SignedDuration::from_mins(30)) {
                s.set_dnd_pause(Update::Set(until));
            }
        })),
        MenuEntry::item(MenuItem::new("For 1 hour").key("dnd-1h").on_select(|s: &mut App| {
            if let Ok(until) = s.now.checked_add(SignedDuration::from_hours(1)) {
                s.set_dnd_pause(Update::Set(until));
            }
        })),
        MenuEntry::item(MenuItem::new("For 2 hours").key("dnd-2h").on_select(|s: &mut App| {
            if let Ok(until) = s.now.checked_add(SignedDuration::from_hours(2)) {
                s.set_dnd_pause(Update::Set(until));
            }
        })),
        MenuEntry::item(MenuItem::new("Until tomorrow").key("dnd-tomorrow").on_select(|s: &mut App| {
            let until = tomorrow_morning(s.now, &s.zone);
            s.set_dnd_pause(Update::Set(until));
        })),
    ];
    menu = menu.item(
        MenuItem::new("Pause notifications")
            .key("self-pause-dnd")
            .icon(&icons::BELL_OFF)
            .submenu(pause_entries, app.profile.dnd_submenu)
            .on_submenu(|s: &mut App, open| s.profile.dnd_submenu = open),
    );

    let my_id = me.id;
    menu.separator()
        .item(MenuItem::new("View profile").key("self-view-profile").icon(&icons::USER).on_select(move |s: &mut App| {
            s.open_profile(my_id);
        }))
        .item(MenuItem::new("Edit profile…").key("self-edit-profile").icon(&icons::PENCIL).on_select_tx(|s: &mut App, tx: &mut Tx| {
            s.open_edit_profile(tx);
            s.profile.dialog_return_focus = Some("self-menu-trigger");
        }))
        .build(k, &mut ui.layer)
}

/// Mounts the open status or profile editor dialog into `ui.layer`, if either is active.
pub fn dialogs(app: &App, ui: &mut Ui<'_>) {
    status_page::dialog(app, ui);
    edit_profile_dialog_view(app, ui);
}

/// Draws the "Edit profile" dialog for updating the reader's own profile fields.
fn edit_profile_dialog_view(app: &App, ui: &mut Ui<'_>) {
    let Some(dialog) = &app.profile.edit_dialog else { return };
    let k = ui.k;
    let submit = |s: &mut App, _: &mut Tx| s.save_profile();

    let system_iana = app.zone.iana_name().map(str::to_owned);
    let tz_input = TextInput::new(&dialog.time_zone)
        .label("Time zone")
        .placeholder("America/New_York")
        .width(None)
        .on_edit(|s: &mut App| s.profile.edit_dialog.as_mut().map_or(&mut s.stray, |d| &mut d.time_zone))
        .on_submit(submit)
        .build(k)
        .key("profile-field-time-zone");
    let mut tz_row = row().w_full().gap(8.0).center_y().child(tz_input.grow(1.0));
    if let Some(sys) = system_iana {
        tz_row = tz_row.child(
            widgets::beside_field(k, "Use system", move |s: &mut App| {
                if let Some(d) = &mut s.profile.edit_dialog {
                    d.time_zone = TextEdit::new(sys.clone());
                    d.error = None;
                }
            })
            .key("profile-use-system-tz"),
        );
    }
    let tz_field = col()
        .key("field-Time zone")
        .w_full()
        .gap(6.0)
        .child(text("Time zone").font(k.ty.text_small_medium).color(k.c.text_base))
        .child(tz_row)
        .child(text("Use an IANA time zone name so colleagues see your local time.").font(k.ty.small).color(k.c.text_muted));

    let mut form = col()
        .w_full()
        .px(20.0)
        .pb(8.0)
        .gap(12.0)
        .child(
            widgets::field(
                k,
                &dialog.display_name,
                "Display name",
                "What people call you",
                |s| s.profile.edit_dialog.as_mut().map_or(&mut s.stray, |d| &mut d.display_name),
                submit,
            )
            .key(PROFILE_FIRST_FIELD),
        )
        .child(
            widgets::field(
                k,
                &dialog.full_name,
                "Full name",
                "Your full name",
                |s| s.profile.edit_dialog.as_mut().map_or(&mut s.stray, |d| &mut d.full_name),
                submit,
            )
            .key("profile-field-full-name"),
        )
        .child(
            widgets::field(
                k,
                &dialog.title,
                "Title",
                "What you do (optional)",
                |s| s.profile.edit_dialog.as_mut().map_or(&mut s.stray, |d| &mut d.title),
                submit,
            )
            .key("profile-field-title"),
        )
        .child(
            row()
                .w_full()
                .gap(12.0)
                .flex_wrap()
                .child(
                    widgets::field(
                        k,
                        &dialog.pronouns,
                        "Pronouns",
                        "she/her, they/them…",
                        |s| s.profile.edit_dialog.as_mut().map_or(&mut s.stray, |d| &mut d.pronouns),
                        submit,
                    )
                    .key("profile-field-pronouns")
                    .grow(1.0)
                    .min_w(160.0),
                )
                .child(
                    widgets::field(
                        k,
                        &dialog.phone,
                        "Phone",
                        "+1 555 0100",
                        |s| s.profile.edit_dialog.as_mut().map_or(&mut s.stray, |d| &mut d.phone),
                        submit,
                    )
                    .key("profile-field-phone")
                    .grow(1.0)
                    .min_w(160.0),
                ),
        )
        .child(tz_field);

    if let Some(error) = &dialog.error {
        form = form.child(widgets::problem(k, error));
    }

    let width = (ui.width - 32.0).min(k.text_size(500.0).min(680.0));
    let height = (ui.height - 48.0).clamp(320.0, 560.0);
    let return_key = app.profile.dialog_return_focus.unwrap_or("self-menu-trigger");
    Dialog::new("edit-profile-dialog", "Edit profile")
        .width(width)
        .height(height)
        .open(true)
        .focus_return(return_key)
        .on_close(|s: &mut App| s.profile.edit_dialog = None)
        .child(widgets::scroll(k, "edit-profile-scroll", form).grow(1.0).min_h(0.0))
        .child(dialogs::footer(
            widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| {
                let _ = s.profile.close_dialogs(tx);
            })
            .key("profile-edit-cancel"),
            widgets::primary(k, "Save changes", |s: &mut App| s.save_profile()).key("profile-edit-save"),
        ))
        .build(k, &mut ui.layer);
}

/// Returns the live description stored on a bot member for profiles and hover cards.
///
/// Reads [`Member::title`] directly instead of the apps dialog cache so updates and clears
/// announced by [`Event::MemberUpdated`](rivet_core::Event::MemberUpdated) take effect at once.
fn bot_description(member: &Member) -> &str {
    member.title.as_str()
}

/// Combines a member's full name (when distinct from display name) and pronouns into one line.
fn full_name_and_pronouns(member: &Member) -> String {
    let full = (!member.full_name.is_empty() && member.full_name != member.display_name).then_some(member.full_name.as_str());
    let pronouns = (!member.pronouns.is_empty()).then_some(member.pronouns.as_str());
    [full, pronouns].into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// The name that heads a member's profile, and the other one when it says something new.
///
/// "Ada" is only the start of "Ada Lovelace", so the full name alone is enough. Someone called
/// "Countess" gets both.
fn profile_names(member: &Member) -> (String, Option<String>) {
    let (display, full) = (member.display_name.as_str(), member.full_name.as_str());
    if full.is_empty() || full == display {
        return (display.to_owned(), None);
    }
    // The rest must start with a space, or "Al" would count as the start of "Alan Turing".
    if full.strip_prefix(display).is_some_and(|rest| rest.starts_with(char::is_whitespace)) {
        return (full.to_owned(), None);
    }
    (display.to_owned(), Some(full.to_owned()))
}

/// Returns a calm badge for notable roles or deactivated accounts, or `None` for regular members.
#[must_use]
pub fn role_badge(k: &Kit, member: &Member) -> Option<El> {
    if member.deactivated {
        let label = if member.bot { "Disabled" } else { "Deactivated" };
        return Some(Badge::new(label).variant(BadgeVariant::Danger).build(k));
    }
    if member.bot {
        return None;
    }
    match member.role {
        Role::Owner => Some(Badge::new("Owner").variant(BadgeVariant::Accent).build(k)),
        Role::Admin => Some(Badge::new("Admin").variant(BadgeVariant::Accent).build(k)),
        Role::Guest => Some(Badge::new("Guest").variant(BadgeVariant::Warning).build(k)),
        Role::Member => None,
    }
}

/// Plain name for a workspace [`Role`].
#[must_use]
pub fn role_label(role: Role) -> &'static str {
    match role {
        Role::Owner => "Workspace owner",
        Role::Admin => "Workspace admin",
        Role::Member => "Member",
        Role::Guest => "Guest",
    }
}

/// Summarises a member's active status for compact menu rows.
fn format_status_short(status: &Status) -> String {
    let glyph =
        (!status.emoji.is_empty()).then(|| emoji::glyph(&status.emoji).map_or_else(|| format!(":{}:", status.emoji), str::to_owned));
    match (glyph, status.text.is_empty()) {
        (Some(g), false) => format!("{g} {}", status.text),
        (Some(g), true) => g,
        (None, _) => status.text.clone(),
    }
}

/// Summarises why a member's notifications are paused at `now`.
///
/// A pause by hand comes first, then one from their status, then their schedule.
pub(crate) fn paused_summary(member: &Member, now: Timestamp, zone: &TimeZone) -> String {
    if let Some(until) = member.paused_until.filter(|&until| now < until) {
        format!("Notifications paused {}", time::until(until, now, zone))
    } else if let Some(status) = member.active_status(now).filter(|status| status.pause_notifications) {
        status.until.map_or_else(
            || "Notifications paused by status".into(),
            |end| format!("Notifications paused by status {}", time::until(end, now, zone)),
        )
    } else if let Some(schedule) = &member.dnd_schedule {
        format!("Notifications paused on schedule until {}", schedule.end.strftime("%-I:%M %p"))
    } else {
        "Notifications paused on schedule".into()
    }
}

/// Formats a daily [`DndSchedule`] into a short human-readable string such as `10:00 PM – 8:00 AM · Mon–Fri`.
pub(crate) fn format_schedule(schedule: &DndSchedule) -> String {
    let start = schedule.start.strftime("%-I:%M %p");
    let end = schedule.end.strftime("%-I:%M %p");
    let days = format_days(&schedule.days);
    format!("{start} – {end} · {days}")
}

/// Formats a sorted slice of [`Weekday`]s compactly.
fn format_days(days: &[Weekday]) -> String {
    if days.len() == 7 {
        return "Every day".into();
    }
    if days == [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri] {
        return "Mon–Fri".into();
    }
    days.iter()
        .map(|d| match d {
            Weekday::Mon => "Mon",
            Weekday::Tue => "Tue",
            Weekday::Wed => "Wed",
            Weekday::Thu => "Thu",
            Weekday::Fri => "Fri",
            Weekday::Sat => "Sat",
            Weekday::Sun => "Sun",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    //! Unit tests for the names that head a profile.

    use rivet_core::samples;

    use super::*;

    /// Checks that a name is never said twice, and that a different one is kept.
    #[test]
    fn a_profile_says_each_name_once() {
        for (display, full, want) in [
            ("Ada", "Ada Lovelace", ("Ada Lovelace", None)),
            ("Ada Lovelace", "Ada Lovelace", ("Ada Lovelace", None)),
            ("Ada", "", ("Ada", None)),
            ("Countess", "Ada Lovelace", ("Countess", Some("Ada Lovelace"))),
            ("Al", "Alan Turing", ("Al", Some("Alan Turing"))),
        ] {
            let member = Member { display_name: display.into(), full_name: full.into(), ..samples::member() };
            let (headline, other) = profile_names(&member);
            assert_eq!((headline.as_str(), other.as_deref()), want, "{display:?}, {full:?}");
        }
    }
}
