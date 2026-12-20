//! Start-at-login integration behind a testable [`LoginStart`] trait.
//!
//! Each operating system uses its native login-item mechanism via [`rune::login_item`]:
//! - **Linux:** An XDG autostart entry at `$XDG_CONFIG_HOME/autostart/dev.rivet.Rivet.desktop`
//!   (or `$HOME/.config/autostart`), launching Rivet with `--background` and preferring `$APPIMAGE`
//!   when running as an AppImage.
//! - **macOS 13+:** `SMAppService.mainAppService` (`ServiceManagement.framework`). Untested on
//!   live macOS because CI runs on Linux. This service starts only the default profile.
//! - **Windows:** Per-user `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` launching Rivet
//!   with `--background`, also reading `Explorer\StartupApproved\Run` to detect Task Manager
//!   overrides. Untested on live Windows because CI runs on Linux.
//!
//! Named profiles use separate Linux and Windows entries with a `--profile` argument.
//!
//! The displayed state is always queried from the OS (never trusted from a cached preference), so
//! removing Rivet's startup entry outside the app is reflected immediately when opening
//! Preferences.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use rune::login_item::{LoginItemError, LoginItemOptions, LoginItemStatus};

use crate::app::App;
use crate::launch::APP_ID;

/// Command-line argument passed by login-item entries so Rivet can start quietly in the tray.
pub const BACKGROUND_ARG: &str = "--background";

/// Real start-at-login state reported by the operating system.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LoginStartStatus {
    /// Querying the operating system off the UI thread.
    #[default]
    Checking,
    /// Registered and allowed to start when the person signs in.
    Enabled,
    /// Not registered to start at login.
    Disabled,
    /// Registered, but blocked until the person allows Rivet in system settings (macOS Login Items
    /// or Windows Startup Apps).
    NeedsApproval,
    /// Start at login is unavailable in this environment (for example an unbundled macOS binary or
    /// a sandbox without a queryable autostart service).
    Unavailable(String),
}

impl LoginStartStatus {
    /// Whether start at login is currently active.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled)
    }

    /// Whether the switch can be toggled by the person right now.
    #[must_use]
    pub const fn is_toggleable(&self) -> bool {
        matches!(self, Self::Enabled | Self::Disabled | Self::NeedsApproval)
    }
}

/// Platform interface for querying and changing Rivet's native start-at-login entry.
///
/// Every method may perform filesystem, registry, or OS daemon calls and must be invoked off the
/// UI thread via [`crate::backend::Backend::background`].
pub trait LoginStart: Send + Sync {
    /// Queries the operating system for the real start-at-login state right now.
    fn status(&self) -> LoginStartStatus;

    /// Enables (`enabled == true`) or disables (`enabled == false`) start at login and returns the
    /// resulting real state.
    ///
    /// # Errors
    ///
    /// Returns a plain user-facing error sentence when the system refuses or fails the change.
    fn set_enabled(&self, enabled: bool) -> Result<LoginStartStatus, String>;

    /// Opens the operating system's Login Items settings page, when supported (macOS 13+).
    ///
    /// # Errors
    ///
    /// Returns a plain user-facing sentence when unsupported or opening fails.
    fn open_system_settings(&self) -> Result<(), String>;

    /// Whether [`Self::open_system_settings`] is supported on this platform.
    fn supports_system_settings(&self) -> bool {
        false
    }
}

/// Builds the [`LoginItemOptions`] shared by every live [`SystemLoginStart`] call.
fn options(profile: Option<&str>) -> LoginItemOptions {
    let base = LoginItemOptions::new().arg(BACKGROUND_ARG);
    match profile {
        None => base.app_id(APP_ID).display_name("Rivet"),
        Some(name) => base.app_id(format!("{APP_ID}.profile-{name}")).display_name(format!("Rivet ({name})")).args(["--profile", name]),
    }
}

/// Maps [`LoginItemStatus`] to Rivet's [`LoginStartStatus`].
fn map_status(status: LoginItemStatus) -> LoginStartStatus {
    match status {
        LoginItemStatus::Enabled => LoginStartStatus::Enabled,
        LoginItemStatus::Disabled => LoginStartStatus::Disabled,
        LoginItemStatus::RequiresApproval => LoginStartStatus::NeedsApproval,
        LoginItemStatus::NotFound => LoginStartStatus::Unavailable("Install the Rivet app bundle to turn on start at login.".into()),
        LoginItemStatus::Unsupported => LoginStartStatus::Unavailable("Start at login isn't available on this system.".into()),
    }
}

/// Formats a [`LoginItemError`] as a short, plain sentence for the person.
fn map_error(error: &LoginItemError) -> String {
    match error {
        LoginItemError::Denied(_) => "Your system blocked this change. Allow Rivet in your system startup settings.".into(),
        LoginItemError::Unsupported(_) => "Start at login isn't available on this system.".into(),
        LoginItemError::Invalid(_) | LoginItemError::Failed(_) => {
            "Couldn't update start at login. Check your permissions and try again.".into()
        }
    }
}

/// Live OS-backed [`LoginStart`] using [`rune::login_item`].
#[derive(Debug, Default)]
pub struct SystemLoginStart {
    /// The validated launch profile, or the default when absent.
    profile: Option<String>,
}

impl SystemLoginStart {
    /// Selects the login entry for the profile resolved at startup.
    #[must_use]
    pub fn new(profile: Option<&str>) -> Self {
        Self { profile: profile.map(str::to_owned) }
    }

    /// macOS ignores launch arguments for the main app login item.
    fn options(&self) -> Result<LoginItemOptions, String> {
        if cfg!(target_os = "macos") && self.profile.is_some() {
            return Err("On macOS, only the default profile can start at login.".into());
        }
        Ok(options(self.profile.as_deref()))
    }
}

impl LoginStart for SystemLoginStart {
    fn status(&self) -> LoginStartStatus {
        match self.options() {
            Ok(options) => map_status(rune::login_item::status_with(&options)),
            Err(reason) => LoginStartStatus::Unavailable(reason),
        }
    }

    fn set_enabled(&self, enabled: bool) -> Result<LoginStartStatus, String> {
        rune::login_item::set_enabled_with(enabled, &self.options()?).map(map_status).map_err(|err| map_error(&err))
    }

    fn open_system_settings(&self) -> Result<(), String> {
        rune::login_item::open_settings().map_err(|_| "Open your system's Login Items settings to allow Rivet.".to_owned())
    }

    fn supports_system_settings(&self) -> bool {
        cfg!(target_os = "macos")
    }
}

/// Silent no-op [`LoginStart`] for headless snapshots and demos; never touches the host OS.
#[derive(Debug)]
pub struct NullLoginStart {
    /// Fixed status reported to the UI.
    status: LoginStartStatus,
}

impl Default for NullLoginStart {
    fn default() -> Self {
        Self { status: LoginStartStatus::Disabled }
    }
}

impl NullLoginStart {
    /// Creates a no-op backend reporting `status`.
    #[must_use]
    pub const fn with_status(status: LoginStartStatus) -> Self {
        Self { status }
    }
}

impl LoginStart for NullLoginStart {
    fn status(&self) -> LoginStartStatus {
        self.status.clone()
    }

    fn set_enabled(&self, enabled: bool) -> Result<LoginStartStatus, String> {
        Ok(if enabled { LoginStartStatus::Enabled } else { LoginStartStatus::Disabled })
    }

    fn open_system_settings(&self) -> Result<(), String> {
        Err("System login settings aren't available in headless mode.".into())
    }
}

/// Recorded state behind [`FakeLoginStart`] so tests can inspect and mutate OS state directly
/// (for example simulating external removal outside Rivet).
#[derive(Debug)]
pub struct FakeLoginStartLog {
    /// Current real OS state returned by [`LoginStart::status`].
    pub status: LoginStartStatus,
    /// Optional error returned on the next [`LoginStart::set_enabled`] call.
    pub next_error: Option<String>,
    /// Whether [`LoginStart::supports_system_settings`] returns `true`.
    pub supports_settings: bool,
    /// Number of times [`LoginStart::status`] was queried.
    pub status_queries: usize,
    /// Every argument passed to [`LoginStart::set_enabled`], in order.
    pub set_calls: Vec<bool>,
    /// Number of times [`LoginStart::open_system_settings`] was called.
    pub settings_opened: usize,
}

impl Default for FakeLoginStartLog {
    fn default() -> Self {
        Self {
            status: LoginStartStatus::Disabled,
            next_error: None,
            supports_settings: false,
            status_queries: 0,
            set_calls: Vec::new(),
            settings_opened: 0,
        }
    }
}

/// Shared handle to a [`FakeLoginStart`]'s recorded state for tests.
#[derive(Clone, Debug)]
pub struct FakeLoginStartHandle {
    /// Shared interior-mutable fake state.
    log: Arc<Mutex<FakeLoginStartLog>>,
}

impl FakeLoginStartHandle {
    /// Runs `f` with read access to the fake log.
    pub fn inspect<R>(&self, f: impl FnOnce(&FakeLoginStartLog) -> R) -> R {
        let guard = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        f(&guard)
    }

    /// Runs `f` with mutable access to the fake log (for example removing the item outside Rivet).
    pub fn mutate<R>(&self, f: impl FnOnce(&mut FakeLoginStartLog) -> R) -> R {
        let mut guard = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut guard)
    }
}

/// Deterministic in-memory [`LoginStart`] for unit and integration tests.
#[derive(Debug)]
pub struct FakeLoginStart {
    /// Shared log mutated on every trait call.
    log: Arc<Mutex<FakeLoginStartLog>>,
}

impl FakeLoginStart {
    /// Creates a fake start-at-login backend starting in `initial` state alongside its handle.
    #[must_use]
    pub fn new(initial: LoginStartStatus) -> (Self, FakeLoginStartHandle) {
        let log = Arc::new(Mutex::new(FakeLoginStartLog { status: initial, ..FakeLoginStartLog::default() }));
        (Self { log: Arc::clone(&log) }, FakeLoginStartHandle { log })
    }
}

impl LoginStart for FakeLoginStart {
    fn status(&self) -> LoginStartStatus {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        log.status_queries += 1;
        log.status.clone()
    }

    fn set_enabled(&self, enabled: bool) -> Result<LoginStartStatus, String> {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        log.set_calls.push(enabled);
        if let Some(error) = log.next_error.take() {
            return Err(error);
        }
        log.status = if enabled { LoginStartStatus::Enabled } else { LoginStartStatus::Disabled };
        Ok(log.status.clone())
    }

    fn open_system_settings(&self) -> Result<(), String> {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        log.settings_opened += 1;
        if log.supports_settings { Ok(()) } else { Err("Open your system startup settings to allow Rivet.".into()) }
    }

    fn supports_system_settings(&self) -> bool {
        self.log.lock().unwrap_or_else(PoisonError::into_inner).supports_settings
    }
}

/// Start-at-login state owned by [`App`].
pub struct AutostartState {
    /// OS or fake backend queried off the UI thread.
    backend: Arc<dyn LoginStart>,
    /// Last real state reported by `backend`.
    pub status: LoginStartStatus,
    /// `true` while an enable/disable request is running off the UI thread.
    pub busy: bool,
    /// Plain error message from the last failed toggle or settings open.
    pub error: Option<String>,
    /// Monotonic counter so stale status checks cannot overwrite a newer toggle result.
    generation: u64,
}

impl Default for AutostartState {
    fn default() -> Self {
        Self::new(Arc::new(NullLoginStart::default()))
    }
}

impl fmt::Debug for AutostartState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutostartState")
            .field("status", &self.status)
            .field("busy", &self.busy)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl AutostartState {
    /// Creates an [`AutostartState`] wired to `backend` (defaulting to [`LoginStartStatus::Disabled`]
    /// until [`App::refresh_autostart`] runs).
    #[must_use]
    pub fn new(backend: Arc<dyn LoginStart>) -> Self {
        Self { backend, status: LoginStartStatus::Disabled, busy: false, error: None, generation: 0 }
    }

    /// Whether the underlying platform can open its Login Items settings pane.
    #[must_use]
    pub fn supports_system_settings(&self) -> bool {
        self.backend.supports_system_settings()
    }
}

impl App {
    /// Replaces the start-at-login backend (used by live startup and tests).
    pub fn set_autostart_backend(&mut self, backend: Arc<dyn LoginStart>) {
        self.autostart = AutostartState::new(backend);
    }

    /// Queries the real start-at-login state off the UI thread so external removals are reflected.
    pub fn refresh_autostart(&mut self) {
        if self.autostart.busy {
            return;
        }
        self.autostart.generation += 1;
        let generation = self.autostart.generation;
        let backend = Arc::clone(&self.autostart.backend);
        self.backend.background(
            move || backend.status(),
            move |app, status| {
                if app.autostart.generation != generation {
                    return;
                }
                app.autostart.status = status;
            },
        );
    }

    /// Toggles start at login off the UI thread and updates state from the real OS answer.
    pub fn toggle_autostart(&mut self) {
        if self.autostart.busy || !self.autostart.status.is_toggleable() {
            return;
        }
        let enable = !self.autostart.status.is_enabled();
        self.autostart.busy = true;
        self.autostart.error = None;
        self.autostart.generation += 1;
        let generation = self.autostart.generation;
        let backend = Arc::clone(&self.autostart.backend);
        self.backend.background(
            move || backend.set_enabled(enable),
            move |app, result| {
                if app.autostart.generation != generation {
                    return;
                }
                app.autostart.busy = false;
                match result {
                    Ok(status) => {
                        app.autostart.status = status;
                        app.autostart.error = None;
                    }
                    Err(reason) => {
                        app.autostart.error = Some(reason);
                        // Re-probe so the switch always reflects reality after a failed change.
                        app.refresh_autostart();
                    }
                }
            },
        );
    }

    /// Opens the OS Login Items settings page off the UI thread (macOS 13+).
    pub fn open_autostart_settings(&mut self) {
        let backend = Arc::clone(&self.autostart.backend);
        self.backend.background(
            move || backend.open_system_settings(),
            |app, result| {
                if let Err(reason) = result {
                    app.autostart.error = Some(reason);
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    //! Login entries without OS access.

    use super::*;

    /// Named profiles have independent entries and pass the name to the background process.
    #[test]
    fn login_arguments_and_identity_follow_the_profile() {
        let default = options(None);
        let work = options(Some("work"));
        assert_eq!(default.launch_args(), [BACKGROUND_ARG]);
        assert_eq!(work.launch_args(), [BACKGROUND_ARG, "--profile", "work"]);
        assert_ne!(default.app_id_override(), work.app_id_override());
        assert_ne!(work.app_id_override(), options(Some("home")).app_id_override());
    }
}
