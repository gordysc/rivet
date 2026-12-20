//! Signing in, making an account, and choosing, making or joining a workspace.

use rivet_client::api::Api;
use rivet_client::session::{SavedAccount, SavedServer};
use rivet_core::account::{
    Account, MIN_PASSWORD, Me, MeOutput, Secret, Session, SignIn as SignInCall, SignInOutput, SignUp, VerifyTwoFactor,
};
use rivet_core::workspace::{AcceptInvite, Create, WorkspaceEntry};
use rivet_core::{ApiError, ErrorCode};
use rune::{El, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use url::{Host, Url};

use crate::app::App;
use crate::cache::{self, LoadedCache};
use crate::ui::{Ui, avatar, widgets};
use crate::{icons, saved, theme};

/// The server a new window suggests: one on this computer, as `make server/run` starts.
const SUGGESTED_SERVER: &str = "localhost:7400";
/// The key of the field for the second step's code, which takes the keyboard when it shows.
const CODE_FIELD: &str = "second-step-code";

/// The forms' state.
pub struct SignIn {
    /// Making an account, rather than using one.
    pub new_account: bool,
    /// The server's address, as typed.
    pub server: TextEdit,
    /// The account's email.
    pub email: TextEdit,
    /// The person's name, for a new account.
    pub name: TextEdit,
    /// The account's password.
    pub password: TextEdit,
    /// What the server gave for the right password, when the account asks for a second step. It shows
    /// the form for that step.
    pub challenge: Option<Secret>,
    /// The second step's code, from an authenticator app or a recovery code.
    pub second_step: TextEdit,
    /// The name of a workspace to make.
    pub workspace: TextEdit,
    /// An invite's code.
    pub code: TextEdit,
    /// Waiting for the server.
    pub busy: bool,
    /// Why the last try didn't work.
    pub error: Option<String>,
}

// Pre-fills `server` with `SUGGESTED_SERVER` instead of an empty field.
impl Default for SignIn {
    fn default() -> Self {
        Self {
            new_account: false,
            server: TextEdit::new(SUGGESTED_SERVER),
            email: TextEdit::default(),
            name: TextEdit::default(),
            password: TextEdit::default(),
            challenge: None,
            second_step: TextEdit::default(),
            workspace: TextEdit::default(),
            code: TextEdit::default(),
            busy: false,
            error: None,
        }
    }
}

/// Reads an address the way people type it: without a scheme it's `https`, or `http` for a server on
/// this computer.
///
/// # Errors
///
/// Returns a plain user-facing message when `typed` is empty or cannot be parsed as a URL.
fn address(typed: &str) -> Result<Url, String> {
    let typed = typed.trim();
    let unreadable = || "That doesn't look like a server's address. It should be like chat.example.com.".to_owned();
    if typed.is_empty() {
        return Err("Type your server's address first. Whoever runs Rivet for you knows it.".into());
    }
    if typed.contains("://") {
        return Url::parse(typed).map_err(|_| unreadable());
    }
    let url = Url::parse(&format!("https://{typed}")).map_err(|_| unreadable())?;
    let local = match url.host() {
        Some(Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if local { Url::parse(&format!("http://{typed}")).map_err(|_| unreadable()) } else { Ok(url) }
}

impl App {
    /// Loads saved state off the UI thread if needed, then signs back in as whoever was last.
    pub fn resume(&mut self) {
        if !self.saved_loaded {
            if let Some(path) = self.saved_path.clone() {
                self.sign_in.busy = true;
                self.backend.background(
                    move || saved::load(&path),
                    |app, loaded| {
                        app.saved = loaded;
                        app.saved_loaded = true;
                        app.sign_in.busy = false;
                        app.resume_with_loaded();
                    },
                );
                return;
            }
            self.saved_loaded = true;
            self.sign_in.busy = false;
        }
        self.resume_with_loaded();
    }

    /// Signs back in as whoever was last in [`App::saved`], reading their token and last cached
    /// workspace off the UI thread so the app can draw at once even offline.
    fn resume_with_loaded(&mut self) {
        let Some(server) = self.saved.last_server.clone() else {
            self.resolve_pending_link(None);
            return;
        };
        let Some(known) = self.saved.servers.iter().find(|known| known.url == server) else {
            self.resolve_pending_link(None);
            return;
        };
        self.sign_in.server = TextEdit::new(shown_address(&server));
        let Some(account_id) = known.last_account else {
            self.resolve_pending_link(None);
            return;
        };
        let saved_account = known.accounts.iter().find(|known| known.id == account_id).cloned();
        if let Some(account) = &saved_account {
            self.sign_in.email = TextEdit::new(account.email.clone());
        }
        let last_workspace = saved_account.as_ref().and_then(|account| account.last_workspace);
        let cache_store = self.cache_store.clone();
        self.sign_in.busy = true;
        self.backend.background(
            {
                // Clone `server` inside a block so `move` takes the clone and leaves `server` for the second closure.
                let server = server.clone();
                move || {
                    let token = saved::token(&server, account_id);
                    let cached: Option<LoadedCache> = match (&token, cache_store, last_workspace) {
                        (Ok(Some(_)), Some(store), Some(workspace)) => {
                            cache::load_existing_workspace(&store, &server, account_id, workspace)
                        }
                        _ => None,
                    };
                    (token, cached)
                }
            },
            move |app, (found, cached)| {
                // Ignore a late keychain read if the user already started signing in manually.
                if app.account.is_some() || app.backend.api().is_some() {
                    return;
                }
                match found {
                    Ok(Some(token)) => {
                        if let (Some(loaded), Some(workspace), Some(saved_account)) = (cached, last_workspace, saved_account) {
                            let account = Account {
                                id: saved_account.id,
                                email: saved_account.email,
                                name: saved_account.name,
                                email_verified: true,
                                totp_enabled: false,
                                created_at: jiff::Timestamp::UNIX_EPOCH,
                            };
                            app.open_from_startup_cache(server, account, token, workspace, loaded);
                        } else {
                            app.arrive(server, token);
                        }
                    }
                    Ok(None) => {
                        app.sign_in.busy = false;
                        app.resolve_pending_link(None);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "couldn't read the keychain");
                        app.sign_in.busy = false;
                        app.sign_in.error = Some("Your keychain couldn't be opened, so please sign in again.".into());
                        app.pending_link = None;
                    }
                }
            },
        );
    }

    /// Uses a token that's known to have worked, and shows the workspace that was open last.
    fn arrive(&mut self, server: Url, token: Secret) {
        match Api::new(server) {
            Ok(api) => self.backend.set_api(Some(api.with_token(token))),
            Err(error) => return self.sign_in_failed(error.to_string()),
        }
        self.backend.call(Me {}, |app, answer: Result<MeOutput, ApiError>| {
            app.sign_in.busy = false;
            app.sign_in.challenge = None;
            match answer {
                Ok(me) => app.signed_in(me),
                // An ended session is nothing to be alarmed about: signing in again is what's asked.
                Err(error) if error.code == ErrorCode::Unauthenticated => {
                    app.backend.set_api(None);
                    app.resolve_pending_link(None);
                }
                Err(error) => {
                    app.sign_in.error = Some(error.message);
                    app.pending_link = None;
                }
            }
        });
    }

    /// Stores the account and workspaces returned by `Me`, prunes any removed workspace caches,
    /// then opens the workspace targeted by a queued cold-start link (if signed in to it) or the
    /// last/first workspace.
    fn signed_in(&mut self, me: MeOutput) {
        self.reconcile_account(me);
        let preferred = self.pending_link_workspace();
        let last = self.saved_account().and_then(|account| account.last_workspace);
        let open = preferred
            .or_else(|| self.workspaces.iter().find(|entry| Some(entry.workspace.id) == last).map(|entry| entry.workspace.id))
            .or_else(|| self.workspaces.first().map(|entry| entry.workspace.id));
        if let Some(id) = open {
            self.open_workspace(id);
        } else {
            self.resolve_pending_link(None);
        }
    }

    /// Sends the form for signing in or making an account.
    fn submit_sign_in(&mut self, tx: &mut Tx) {
        if self.sign_in.busy {
            return;
        }
        // Only some accounts ask for a code. This waits until the field shows, and is dropped at the next key.
        tx.focus_when_shown(CODE_FIELD, false);
        let form = &self.sign_in;
        let (email, password, name) =
            (form.email.text.trim().to_owned(), Secret::new(form.password.text.clone()), form.name.text.trim().to_owned());
        let checked = address(&form.server.text).and_then(|url| {
            if email.is_empty() || password.expose().is_empty() || (form.new_account && name.is_empty()) {
                return Err("Fill in every field first.".to_owned());
            }
            if form.new_account && password.expose().chars().count() < MIN_PASSWORD {
                return Err(format!("Choose a password of at least {MIN_PASSWORD} characters."));
            }
            Api::new(url).map_err(|error| error.to_string())
        });
        let api = match checked {
            Ok(api) => api,
            Err(reason) => return self.sign_in_failed(reason),
        };
        let new_account = form.new_account;
        self.sign_in.busy = true;
        self.sign_in.error = None;
        self.backend.set_api(Some(api));
        if new_account {
            self.backend.call(SignUp { email, name, password }, App::session_began);
        } else {
            self.backend.call(SignInCall { email, password }, App::password_answered);
        }
    }

    /// Signs in after the right password, or asks for the second step.
    fn password_answered(&mut self, answer: Result<SignInOutput, ApiError>) {
        match answer {
            Ok(SignInOutput::SignedIn { session }) => self.session_began(Ok(session)),
            Ok(SignInOutput::TwoFactor { challenge }) => {
                // The challenge stands for the password from here on.
                self.sign_in.password = TextEdit::default();
                self.sign_in.second_step = TextEdit::default();
                self.sign_in.challenge = Some(challenge);
                self.sign_in.busy = false;
            }
            Err(error) => self.sign_in_failed(error.message),
        }
    }

    /// Sends the second step's code.
    fn submit_second_step(&mut self) {
        // A clone, because the request takes its own copy and a wrong code needs this one again.
        let Some(challenge) = self.sign_in.challenge.clone().filter(|_| !self.sign_in.busy) else { return };
        let code = self.sign_in.second_step.text.trim().to_owned();
        if code.is_empty() {
            return self.sign_in_failed("Type the code first.".into());
        }
        self.sign_in.busy = true;
        self.sign_in.error = None;
        self.backend.call(VerifyTwoFactor { challenge, code: Secret::new(code) }, App::second_step_answered);
    }

    /// Signs in after the right code. A wrong one can be tried again, until the server ends the sign-in.
    fn second_step_answered(&mut self, answer: Result<Session, ApiError>) {
        match answer {
            // `arrive` clears the challenge, so this form stays until the workspace takes its place.
            Ok(session) => {
                self.sign_in.second_step = TextEdit::default();
                self.session_began(Ok(session));
            }
            Err(error) => {
                match error.code {
                    ErrorCode::Unauthenticated => self.leave_second_step(),
                    ErrorCode::Invalid => self.sign_in.second_step = TextEdit::default(),
                    // The code may still be right: the server was busy, or couldn't be reached.
                    _ => {}
                }
                self.sign_in_failed(error.message);
            }
        }
    }

    /// Goes back to asking for the email and password.
    fn leave_second_step(&mut self) {
        self.sign_in.challenge = None;
        self.sign_in.second_step = TextEdit::default();
        self.sign_in.error = None;
    }

    /// Clears the busy spinner and displays `reason` on the sign-in form.
    fn sign_in_failed(&mut self, reason: String) {
        self.sign_in.busy = false;
        self.sign_in.error = Some(reason);
    }

    /// Saves the new session to disk and keychain, clears the password, and loads workspaces.
    fn session_began(&mut self, answer: Result<Session, ApiError>) {
        let session = match answer {
            Ok(session) => session,
            Err(error) => return self.sign_in_failed(error.message),
        };
        // Nothing typed is kept longer than it's needed.
        self.sign_in.password = TextEdit::default();
        let Some(server) = self.backend.api().map(|api| api.server().clone()) else { return };
        self.remember(&server, &session.account);
        let (account, token) = (session.account.id, session.token.clone());
        self.backend.background(
            {
                let server = server.clone();
                move || saved::keep_token(&server, account, &token)
            },
            |app, kept| {
                if let Err(error) = kept {
                    tracing::warn!(%error, "couldn't write to the keychain");
                    app.toast_error("Your keychain couldn't be opened, so you'll need to sign in again next time.");
                }
            },
        );
        self.arrive(server, session.token);
    }

    /// Writes down who signed in and where, for next time.
    fn remember(&mut self, server: &Url, account: &Account) {
        let at = self.saved.servers.iter().position(|known| known.url == *server).unwrap_or_else(|| {
            self.saved.servers.push(SavedServer { url: server.clone(), accounts: Vec::new(), last_account: None });
            self.saved.servers.len() - 1
        });
        let known = &mut self.saved.servers[at];
        known.last_account = Some(account.id);
        match known.accounts.iter_mut().find(|known| known.id == account.id) {
            Some(known) => (known.email, known.name) = (account.email.clone(), account.name.clone()),
            None => known.accounts.push(SavedAccount {
                id: account.id,
                email: account.email.clone(),
                name: account.name.clone(),
                last_workspace: None,
                last_channels: std::collections::BTreeMap::new(),
                drafts: std::collections::BTreeMap::new(),
                recent_searches: std::collections::BTreeMap::new(),
                recent_emoji: Vec::new(),
            }),
        }
        self.saved.last_server = Some(server.clone());
        self.save();
    }

    /// Submits the new-workspace form when its name is non-empty and no request is in flight.
    fn create_workspace(&mut self) {
        let name = self.sign_in.workspace.text.trim().to_owned();
        if self.sign_in.busy || name.is_empty() {
            return;
        }
        self.sign_in.busy = true;
        self.sign_in.error = None;
        crate::actions::workspaces::dispatch_create(self, Create { name, org_id: None }, App::workspace_gained);
    }

    /// Submits the invite-code form when its code is non-empty and no request is in flight.
    fn accept_invite(&mut self) {
        // A link carries the code in its fragment. Accept old, bare codes too.
        let input = self.sign_in.code.text.trim();
        let code = input.strip_prefix("rivet://invite#").unwrap_or(input).to_owned();
        if self.sign_in.busy || code.is_empty() {
            return;
        }
        self.sign_in.busy = true;
        self.sign_in.error = None;
        self.backend.call(AcceptInvite { code: Secret::new(code) }, App::workspace_gained);
    }

    /// Records a newly created or joined workspace and opens it.
    fn workspace_gained(&mut self, answer: Result<WorkspaceEntry, ApiError>) {
        self.sign_in.busy = false;
        match answer {
            Ok(entry) => {
                let id = entry.workspace.id;
                if self.workspaces.iter().all(|known| known.workspace.id != id) {
                    self.workspaces.push(entry);
                }
                self.sign_in.workspace = TextEdit::default();
                self.sign_in.code = TextEdit::default();
                self.open_workspace(id);
            }
            Err(error) => self.sign_in.error = Some(error.message),
        }
    }
}

/// An address without what people don't type.
fn shown_address(url: &Url) -> String {
    let shown = url.as_str().trim_end_matches('/');
    shown.strip_prefix("https://").unwrap_or(shown).to_owned()
}

/// The page for someone who isn't in a workspace yet.
#[must_use]
pub fn view(app: &App, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let body = match &app.account {
        Some(account) => choose(app, account, ui),
        None if app.sign_in.challenge.is_some() => second_step_form(app, ui),
        None => account_form(app, ui),
    };
    let mark_size = k.text_size(32.0).min(42.0);
    let card = col()
        .key("page")
        .w_full()
        .max_w(k.text_size(400.0).min(520.0))
        .my(48.0)
        .gap(20.0)
        .child(
            row()
                .gap(10.0)
                .center_y()
                .child(
                    row()
                        .size(mark_size, mark_size)
                        .radius(9.0)
                        .center()
                        .fill(theme::tokens(k).copper)
                        .a11y_hidden()
                        .child(icon(&icons::MESSAGES, k.text_size(19.0).min(26.0)).color(k.c.white)),
                )
                .child(text("Rivet").font(k.text(TextStyle::new(17.0, 650.0))).color(k.c.text_base)),
        )
        .child(body);
    el().w_full().h_full().fill(k.c.bg_base).child(widgets::scroll(
        k,
        "sign-in",
        col().w_full().min_h(ui.height).px(24.0).items_center().justify_center().child(card),
    ))
}

/// Draws a large page heading with a muted subtitle underneath.
fn heading(ui: &Ui<'_>, title: &str, detail: &str) -> El {
    let k = ui.k;
    col()
        .w_full()
        .gap(6.0)
        .child(text(title.to_owned()).font(k.text(widgets::DISPLAY)).color(k.c.text_base).role("heading").wrap())
        .child(text(detail.to_owned()).font(k.ty.body).color(k.c.text_muted).wrap())
}

/// Draws the sign-in or create-account form depending on [`SignIn::new_account`].
fn account_form(app: &App, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let form = &app.sign_in;
    let submit = |s: &mut App, tx: &mut Tx| s.submit_sign_in(tx);
    let (title, detail, verb, other, switch) = if form.new_account {
        ("Make your account", "One account works in every workspace on this server.", "Make account", "Already have an account?", "Sign in")
    } else {
        ("Sign in", "Use the account you have on your team's server.", "Sign in", "New here?", "Make an account")
    };
    let mut fields =
        col().w_full().gap(14.0).child(widgets::field(k, &form.server, "Server", "chat.example.com", |s| &mut s.sign_in.server, submit));
    if form.new_account {
        fields = fields.child(widgets::field(k, &form.name, "Full name", "Ada Lovelace", |s| &mut s.sign_in.name, submit));
    }
    fields = fields
        .child(widgets::field(k, &form.email, "Email", "you@example.com", |s| &mut s.sign_in.email, submit))
        .child(widgets::password(k, &form.password, "Password", |s| &mut s.sign_in.password, submit));
    if form.new_account {
        fields = fields.child(
            text(format!("At least {MIN_PASSWORD} characters. A few unrelated words work well."))
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .wrap(),
        );
    }
    let mut body = col().key("account-form").w_full().gap(20.0).child(heading(ui, title, detail)).child(fields.key("fields"));
    if let Some(error) = &form.error {
        body = body.child(widgets::problem(k, error));
    }
    let action = if form.busy {
        row()
            .min_h(k.text_size(32.0))
            .center_y()
            .child(widgets::busy(k, if form.new_account { "Making your account…" } else { "Signing in…" }))
    } else {
        widgets::submit(k, verb, submit)
    };
    body.child(action.key("submit")).child(
        row()
            .gap(4.0)
            .flex_wrap()
            .center_y()
            .child(text(other).font(k.ty.ui).color(k.c.text_muted))
            .child(widgets::quiet(k, switch, |s: &mut App| {
                s.sign_in.new_account = !s.sign_in.new_account;
                s.sign_in.error = None;
            }))
            .key("switch"),
    )
}

/// Draws the form for the second step of signing in.
fn second_step_form(app: &App, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let form = &app.sign_in;
    let mut body = col()
        .key("second-step")
        .w_full()
        .gap(20.0)
        .child(heading(ui, "One more step", "Type the six digits from your authenticator app, or one of your recovery codes."))
        .child(
            widgets::field(k, &form.second_step, "Code", "123456", |s| &mut s.sign_in.second_step, |s, _| s.submit_second_step())
                .key(CODE_FIELD),
        );
    if let Some(error) = &form.error {
        body = body.child(widgets::problem(k, error));
    }
    if form.busy {
        return body.child(row().key("submit").h(32.0).center_y().child(widgets::busy(k, "Signing in…")));
    }
    body.child(widgets::submit(k, "Sign in", |s: &mut App| s.submit_second_step()).key("submit"))
        .child(widgets::quiet(k, "Use another account", |s: &mut App| s.leave_second_step()).key("leave"))
}

/// The reader's workspaces, and ways to get another.
fn choose(app: &App, account: &Account, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let form = &app.sign_in;
    let first = app.workspaces.is_empty();
    let (title, detail) = if first {
        ("Find your team", "Join with a code from someone in a workspace, or start your own.")
    } else {
        ("Choose a workspace", "You can switch between them whenever you like.")
    };
    let mut body = col().key("choose").w_full().gap(20.0).child(heading(ui, title, detail));
    if !first {
        body = body.child(
            app.workspaces.iter().fold(col().w_full().gap(6.0).role("list").label("Workspaces").focus_group(), |list, entry| {
                list.child(workspace(entry, ui))
            }),
        );
    }
    if let Some(error) = &form.error {
        body = body.child(widgets::problem(k, error));
    }
    if form.busy {
        return body.child(widgets::busy(k, "One moment…"));
    }
    body.child(
        row()
            .key("join")
            .w_full()
            .gap(8.0)
            .items_end()
            .child(
                widgets::field(k, &form.code, "Invite code", "Paste the code or link", |s| &mut s.sign_in.code, |s, _| s.accept_invite())
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(widgets::beside_field(k, "Join", |s: &mut App| s.accept_invite())),
    )
    .child(
        row()
            .key("make")
            .w_full()
            .gap(8.0)
            .items_end()
            .child(
                widgets::field(
                    k,
                    &form.workspace,
                    "New workspace",
                    "Your company or team",
                    |s| &mut s.sign_in.workspace,
                    |s, _| {
                        s.create_workspace();
                    },
                )
                .grow(1.0)
                .min_w(0.0),
            )
            .child(widgets::beside_field(k, "Make", |s: &mut App| s.create_workspace())),
    )
    .child(
        row()
            .key("signed-in-as")
            .gap(4.0)
            .flex_wrap()
            .center_y()
            .child(text(format!("Signed in as {}", account.email)).font(k.ty.ui).color(k.c.text_muted).truncate().shrink().min_w(0.0))
            .child(widgets::quiet(k, "Sign out", |s: &mut App| s.ask_to_sign_out())),
    )
}

/// Draws one clickable workspace card in the workspace chooser.
fn workspace(entry: &WorkspaceEntry, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let id = entry.workspace.id;
    row()
        .key(format!("workspace-{id}"))
        .w_full()
        .padding(10.0)
        .gap(12.0)
        .center_y()
        .radius(k.radius.lg)
        .border(1.0, k.c.border_base)
        .hover_fill(k.c.hover)
        .role("listitem")
        .label(format!("Open {}", entry.workspace.name))
        .focusable(true)
        .on_press(move |s: &mut App| s.open_workspace(id))
        .child(avatar::tile(k, id.0, &entry.workspace.name, k.text_size(36.0).min(46.0)))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(text(entry.workspace.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .child(text(entry.org_name.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate()),
        )
        .child(icon(&icons::ARROW_RIGHT, k.text_size(16.0)).color(k.c.icon_muted).a11y_hidden())
}

#[cfg(test)]
mod tests {
    //! Tests for server addresses, and for the second step of signing in.

    use super::*;
    use crate::backend::Backend;
    use crate::demo;

    /// An app that has sent the right password, and was asked for a code.
    fn at_the_second_step() -> App {
        let mut app = demo::signed_out(Backend::null());
        app.sign_in.password = TextEdit::new("correct horse battery");
        app.sign_in.busy = true;
        app.password_answered(Ok(SignInOutput::TwoFactor { challenge: Secret::new("challenge") }));
        app
    }

    /// Checks that the password isn't kept once the server has asked for a code.
    #[test]
    fn the_right_password_can_ask_for_a_code() {
        let app = at_the_second_step();
        assert!(app.sign_in.challenge.is_some());
        assert!(app.sign_in.password.text.is_empty());
        assert!(!app.sign_in.busy);
    }

    /// Checks that only the server ending the sign-in goes back to the password.
    #[test]
    fn a_wrong_code_can_be_tried_again_until_the_sign_in_ends() {
        let mut app = at_the_second_step();
        app.sign_in.second_step = TextEdit::new("111111");
        app.second_step_answered(Err(ApiError::invalid("That code didn't match. Try again.")));
        assert!(app.sign_in.challenge.is_some(), "another code can be tried");
        assert!(app.sign_in.second_step.text.is_empty(), "the wrong code is gone");

        app.sign_in.second_step = TextEdit::new("222222");
        app.second_step_answered(Err(ApiError::new(ErrorCode::RateLimited, "Too many tries.")));
        assert_eq!(app.sign_in.second_step.text, "222222", "a code that wasn't checked is kept");

        app.second_step_answered(Err(ApiError::new(ErrorCode::Unauthenticated, "Too many wrong codes. Sign in again.")));
        assert!(app.sign_in.challenge.is_none(), "the password is needed again");
        assert_eq!(app.sign_in.error.as_deref(), Some("Too many wrong codes. Sign in again."));
    }

    /// Checks scheme defaults for remote and loopback hosts plus invalid address rejections.
    #[test]
    fn addresses_are_read_as_people_type_them() {
        for (typed, meant) in [
            ("chat.example.com", "https://chat.example.com/"),
            (" chat.example.com:8443 ", "https://chat.example.com:8443/"),
            ("localhost:7400", "http://localhost:7400/"),
            ("127.0.0.1:7400", "http://127.0.0.1:7400/"),
            ("127.0.1.1:7400", "http://127.0.1.1:7400/"),
            ("[::1]:7400", "http://[::1]:7400/"),
            ("rivet.localhost", "http://rivet.localhost/"),
            ("10.0.0.5:7400", "https://10.0.0.5:7400/"),
            ("https://chat.example.com/", "https://chat.example.com/"),
        ] {
            assert_eq!(address(typed).as_ref().map(Url::as_str), Ok(meant), "{typed:?}");
        }
        assert!(address("").is_err());
        assert!(address("not an address").is_err());
    }

    /// Checks that `https://` is stripped for display while `http://` stays visible.
    #[test]
    fn a_saved_address_is_shown_as_it_would_be_typed() {
        assert_eq!(shown_address(&Url::parse("https://chat.example.com").unwrap()), "chat.example.com");
        assert_eq!(shown_address(&Url::parse("http://localhost:7400").unwrap()), "http://localhost:7400");
    }
}
