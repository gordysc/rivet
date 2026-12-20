//! Starts the app: logging, the window, and the runtime that talks to the server.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rivet_client::session::SavedState;
use rune::{AppSpec, Chrome, WindowHandle};

use crate::app::App;
use crate::autostart::{BACKGROUND_ARG, SystemLoginStart};
use crate::backend::Backend;
use crate::instance::{self, Acquire, IncomingLaunch, SingleInstance};
use crate::link::{DesktopLink, SCHEME};
use crate::notifier::SystemNotifier;
use crate::updater::{InstallKind, UpdateConfig};
use crate::{demo, demo_files, providers, saved, ui};

/// Names the app to the system, for its windows, keychain entries and links.
pub const APP_ID: &str = "dev.rivet.Rivet";
/// The window's size the first time.
pub const DEFAULT_SIZE: (f32, f32) = (1280.0, 800.0);
/// The smallest window that still shows a conversation beside the sidebar.
pub const MIN_SIZE: (f32, f32) = (860.0, 520.0);
/// Bundled Geist sans and mono font files embedded into the binary at compile time.
const FONTS: &[&[u8]] = &[include_bytes!("../assets/fonts/Geist.ttf"), include_bytes!("../assets/fonts/GeistMono.ttf")];

/// States worth a snapshot, for `--scene` and the tests.
pub const SCENES: &[(&str, fn(&mut App))] = &[
    ("channel", demo::channel_scene),
    ("canvases", demo::canvases_scene),
    ("canvases-empty", demo::canvases_empty_scene),
    ("canvas", demo::canvas_scene),
    ("canvas-beside", demo::canvas_beside_scene),
    ("canvas-cursors", demo::canvas_cursors_scene),
    ("canvas-comments", demo::canvas_comments_scene),
    ("canvas-history", demo::canvas_history_scene),
    ("canvas-share", demo::canvas_share_scene),
    ("canvas-read-only", demo::canvas_read_only_scene),
    ("canvas-unsaved", demo::canvas_unsaved_scene),
    ("bookmarks", demo::bookmarks_scene),
    ("bookmarks-add", demo::bookmarks_add_scene),
    ("bookmarks-preview", demo::bookmarks_preview_scene),
    ("bookmarks-overflow", demo::bookmarks_overflow_scene),
    ("bookmarks-menu", demo::bookmarks_menu_scene),
    ("bookmarks-dialog", demo::bookmarks_dialog_scene),
    ("bookmarks-remove", demo::bookmarks_remove_scene),
    ("bookmarks-picker", demo::bookmarks_picker_scene),
    ("bookmarks-large", demo::bookmarks_large_scene),
    ("bookmarks-offline", demo::bookmarks_offline_scene),
    ("thread", demo::thread_scene),
    ("blocks", demo::blocks_scene),
    ("blocks-small", demo::blocks_small_scene),
    ("blocks-members", demo::blocks_members_scene),
    ("blocks-channels", demo::blocks_channels_scene),
    ("blocks-busy", demo::blocks_busy_scene),
    ("blocks-confirm", demo::blocks_confirm_scene),
    ("blocks-menu", demo::blocks_menu_scene),
    ("blocks-select", demo::blocks_select_scene),
    ("blocks-date", demo::blocks_date_scene),
    ("blocks-time", demo::blocks_time_scene),
    ("blocks-private", demo::private_scene),
    ("blocks-dialog", demo::app_dialog_scene),
    ("blocks-errors", demo::app_errors_scene),
    ("blocks-unknown", demo::unknown_block_scene),
    ("direct", demo::direct_scene),
    ("loading", demo::loading_scene),
    ("older-failed", demo::older_failed_scene),
    ("empty-channel", demo::empty_channel_scene),
    ("new-channel", demo::new_channel_scene),
    ("no-channels", demo::no_channels_scene),
    ("offline", demo::offline_scene),
    ("offline-cached", demo::offline_cached_scene),
    ("writing", demo::writing_scene),
    ("message-buttons", demo::hover_scene),
    ("group-mention", demo::group_mention_scene),
    ("workspace-menu", demo::menu_scene),
    ("find-channel", demo::find_scene),
    ("make-channel", demo::create_scene),
    ("new-message", demo::people_scene),
    ("new-message-search", demo::people_search_scene),
    ("new-message-many", demo::people_many_scene),
    ("invite", demo::invite_scene),
    ("join-invite", demo::join_invite_scene),
    ("invite-sign-in", demo::invite_sign_in_scene),
    ("confirm", demo::confirm_scene),
    ("notices", demo::notices_scene),
    ("sign-in", demo::sign_in_scene),
    ("sign-up", demo::sign_up_scene),
    ("second-step", demo::second_step_scene),
    ("workspaces", demo::workspaces_scene),
    ("first-workspace", demo::first_workspace_scene),
    ("composer-toolbar", demo::composer_toolbar_scene),
    ("slash-menu", demo::slash_menu_scene),
    ("slash-filtered", demo::slash_filtered_scene),
    ("slash-running", demo::slash_running_scene),
    ("slash-error", demo::slash_error_scene),
    ("slash-action", demo::slash_action_scene),
    ("apps-commands", demo::apps_commands_scene),
    ("apps-command-form", demo::apps_command_form_scene),
    ("apps-commands-empty", demo::apps_commands_empty_scene),
    ("suggest-mention", demo::suggest_mention_scene),
    ("suggest-channel", demo::suggest_channel_scene),
    ("suggest-emoji", demo::suggest_emoji_scene),
    ("composer-long", demo::composer_long_scene),
    ("composer-resized", demo::composer_resized_scene),
    ("composer-resized-files", demo::composer_resized_files_scene),
    ("composer-resized-small", demo::composer_resized_small_scene),
    ("editing", demo::editing_scene),
    ("failed-edit", demo::failed_edit_scene),
    ("channel-draft", demo::channel_draft_scene),
    ("preferences-agents", demo::agents_scene),
    ("preferences-agents-enabled", demo::agents_enabled_scene),
    ("agent-question", demo::agent_question_scene),
    ("agent-connected", demo::agent_connected_scene),
    ("agent-settings", demo::agent_settings_scene),
    ("agent-setup", demo::agent_setup_scene),
    ("agent-settings-closed", demo::agent_settings_closed_scene),
    ("agent-activity", demo::agent_activity_scene),
    ("preferences-appearance", demo::preferences_appearance_scene),
    ("preferences-notifications", demo::preferences_notifications_scene),
    ("preferences-notifications-paused", demo::preferences_notifications_paused_scene),
    ("preferences-notifications-unavailable", demo::preferences_notifications_unavailable_scene),
    ("preferences-notifications-large-text", demo::preferences_notifications_large_text_scene),
    ("preferences-accessibility", demo::preferences_accessibility_scene),
    ("preferences-shortcuts", demo::preferences_shortcuts_scene),
    ("preferences-writing", demo::preferences_writing_scene),
    ("preferences-writing-key", demo::preferences_writing_key_scene),
    ("preferences-writing-models", demo::preferences_writing_models_scene),
    ("preferences-writing-refused-key", demo::preferences_writing_refused_key_scene),
    ("preferences-writing-signed-out", demo::preferences_writing_signed_out_scene),
    ("sidebar-paused", demo::sidebar_paused_scene),
    ("sidebar-channel-notifications", demo::sidebar_channel_notifications_scene),
    ("refining", demo::refining_scene),
    ("refined", demo::refined_scene),
    ("compact", demo::compact_scene),
    ("large-text", demo::large_text_scene),
    ("theme-forest", demo::theme_forest_scene),
    ("theme-aubergine", demo::theme_aubergine_scene),
    ("theme-ocean", demo::theme_ocean_scene),
    ("composer-large-text", demo::composer_large_text_scene),
    ("suggest-mention-large-text", demo::suggest_mention_large_text_scene),
    ("composer-forest", demo::composer_forest_scene),
    ("suggest-mention-forest", demo::suggest_mention_forest_scene),
    ("sidebar-collapsed", demo::sidebar_collapsed_scene),
    ("sidebar-unread", demo::sidebar_unread_scene),
    ("sidebar-channel-menu", demo::sidebar_channel_menu_scene),
    ("sidebar-section-menu", demo::sidebar_section_menu_scene),
    ("sidebar-new-section", demo::sidebar_new_section_scene),
    ("sidebar-large-text", demo::sidebar_large_text_scene),
    ("message-menu", demo::message_menu_scene),
    ("message-menu-large-text", demo::message_menu_large_text_scene),
    ("message-menu-forest", demo::message_menu_forest_scene),
    ("reaction-picker", demo::reaction_picker_scene),
    ("pinned-saved", demo::pinned_saved_scene),
    ("jump-highlight", demo::jump_highlight_scene),
    ("thread-broadcast", demo::thread_broadcast_scene),
    ("composer-attachments", demo::composer_attachments_scene),
    ("composer-attach-rename", demo::composer_attach_rename_scene),
    ("composer-attach-waiting", demo::composer_attach_waiting_scene),
    ("composer-drop", demo::composer_drop_scene),
    ("thread-attachments", demo::thread_attachments_scene),
    ("composer-attachments-large-text", demo::composer_attachments_large_text_scene),
    ("composer-attachments-compact", demo::composer_attachments_compact_scene),
    ("details-about", demo::details_about_scene),
    ("details-about-edit", demo::details_about_edit_scene),
    ("details-members", demo::details_members_scene),
    ("details-add-members", demo::details_add_members_scene),
    ("details-add-members-failed", demo::details_add_members_failed_scene),
    ("details-pins", demo::details_pins_scene),
    ("details-files", demo::details_files_scene),
    ("details-settings", demo::details_settings_scene),
    ("create-channel-filled", demo::create_filled_scene),
    ("create-add-people", demo::create_add_people_scene),
    ("profile", demo::profile_scene),
    ("profile-paused", demo::profile_paused_scene),
    ("profile-deactivated", demo::profile_deactivated_scene),
    ("hover-card", demo::hover_card_scene),
    ("self-menu", demo::self_menu_scene),
    ("self-menu-scheduled", demo::self_menu_scheduled_scene),
    ("self-profile-scheduled", demo::self_profile_scheduled_scene),
    ("self-profile-new", demo::self_profile_new_scene),
    ("set-status", demo::set_status_scene),
    ("set-status-emoji", demo::set_status_emoji_scene),
    ("set-status-emoji-search", demo::set_status_emoji_search_scene),
    ("set-status-schedule", demo::set_status_schedule_scene),
    ("set-status-calendar", demo::set_status_calendar_scene),
    ("set-status-times", demo::set_status_times_scene),
    ("set-status-error", demo::set_status_error_scene),
    ("set-status-scheduled", demo::set_status_scheduled_scene),
    ("set-status-scheduled-edit", demo::set_status_scheduled_edit_scene),
    ("set-status-scheduled-cancel", demo::set_status_scheduled_cancel_scene),
    ("set-status-scheduled-empty", demo::set_status_scheduled_empty_scene),
    ("set-status-scheduled-loading", demo::set_status_scheduled_loading_scene),
    ("set-status-scheduled-failed", demo::set_status_scheduled_failed_scene),
    ("set-status-large-text", demo::set_status_large_text_scene),
    ("edit-profile", demo::edit_profile_scene),
    ("edit-profile-zones", demo::edit_profile_zones_scene),
    ("edit-profile-error", demo::edit_profile_error_scene),
    ("edit-profile-discard", demo::edit_profile_discard_scene),
    ("edit-profile-large-text", demo::edit_profile_large_text_scene),
    ("details-large-text", demo::details_large_text_scene),
    ("profile-large-text", demo::profile_large_text_scene),
    ("quick-switcher", demo::quick_switcher_scene),
    ("quick-switcher-typing", demo::quick_switcher_typing_scene),
    ("search-recent", demo::search_recent_scene),
    ("search-results", demo::search_results_scene),
    ("search-docked", demo::search_docked_scene),
    ("search-files", demo::search_files_scene),
    ("search-empty", demo::search_empty_scene),
    ("search-error", demo::search_error_scene),
    ("search-large-text", demo::search_large_text_scene),
    ("channel-preview", demo::channel_preview_scene),
    ("people-directory", demo::people_directory_scene),
    ("people-directory-compact", demo::people_directory_compact_scene),
    ("suggest-mention-groups", demo::suggest_mention_groups_scene),
    ("group-card", demo::group_card_scene),
    ("group-card-disabled", demo::group_card_disabled_scene),
    ("groups-list", demo::groups_list_scene),
    ("groups-empty", demo::groups_empty_scene),
    ("groups-form-error", demo::groups_form_error_scene),
    ("groups-members", demo::groups_members_scene),
    ("groups-readonly", demo::groups_readonly_scene),
    ("link-preview", demo::link_preview_scene),
    ("link-preview-no-image", demo::link_preview_no_image_scene),
    ("link-previews-stacked", demo::link_previews_stacked_scene),
    ("link-preview-loading", demo::link_preview_loading_scene),
    ("link-preview-failed", demo::link_preview_failed_scene),
    ("link-expansion", demo::link_expansion_scene),
    ("settings-general", |app| demo::settings_scene(app, "general")),
    ("settings-members", |app| demo::settings_scene(app, "members")),
    ("settings-invites", |app| demo::settings_scene(app, "invites")),
    ("settings-sign-in", |app| demo::settings_scene(app, "sign-in")),
    ("settings-data", |app| demo::settings_scene(app, "data")),
    ("settings-hold-form", |app| demo::settings_scene(app, "hold-form")),
    ("settings-hold-items", |app| demo::settings_scene(app, "hold-items")),
    ("settings-imports-upload", |app| demo::archive_scene(app, "imports-upload")),
    ("settings-release", |app| demo::settings_scene(app, "release")),
    ("settings-channel-rule", |app| demo::settings_scene(app, "channel-rule")),
    ("settings-data-empty", |app| demo::settings_scene(app, "data-empty")),
    ("settings-data-loading", |app| demo::settings_scene(app, "data-loading")),
    ("settings-data-error", |app| demo::settings_scene(app, "data-error")),
    ("settings-data-offline", |app| demo::settings_scene(app, "data-offline")),
    ("settings-imports-empty", |app| demo::archive_scene(app, "imports-empty")),
    ("settings-imports-loading", |app| demo::archive_scene(app, "imports-loading")),
    ("settings-imports-error", |app| demo::archive_scene(app, "imports-error")),
    ("settings-imports-offline", |app| demo::archive_scene(app, "imports-offline")),
    ("settings-imports-running", |app| demo::archive_scene(app, "imports-running")),
    ("settings-imports-review", |app| demo::archive_scene(app, "imports-review")),
    ("settings-imports-confirm", |app| demo::archive_scene(app, "imports-confirm")),
    ("settings-imports-report", |app| demo::archive_scene(app, "imports-report")),
    ("settings-imports-stopped", |app| demo::archive_scene(app, "imports-stopped")),
    ("settings-exports-empty", |app| demo::archive_scene(app, "exports-empty")),
    ("settings-exports-loading", |app| demo::archive_scene(app, "exports-loading")),
    ("settings-exports-error", |app| demo::archive_scene(app, "exports-error")),
    ("settings-exports-offline", |app| demo::archive_scene(app, "exports-offline")),
    ("settings-exports-running", |app| demo::archive_scene(app, "exports-running")),
    ("settings-exports-form", |app| demo::archive_scene(app, "exports-form")),
    ("settings-exports-confirm", |app| demo::archive_scene(app, "exports-confirm")),
    ("settings-exports-finished", |app| demo::archive_scene(app, "exports-finished")),
    ("settings-audit", |app| demo::settings_scene(app, "audit")),
    ("settings-empty", |app| demo::settings_scene(app, "empty")),
    ("settings-loading", |app| demo::settings_scene(app, "loading")),
    ("settings-error", |app| demo::settings_scene(app, "error")),
    ("settings-admin", |app| demo::settings_scene(app, "admin")),
    ("settings-secret", |app| demo::settings_scene(app, "secret")),
    ("settings-retention", |app| demo::settings_scene(app, "retention")),
    ("settings-large", |app| demo::settings_scene(app, "large")),
    ("files-gallery", demo_files::files_gallery_scene),
    ("files-messages", demo_files::files_messages_scene),
    ("files-states", demo_files::files_states_scene),
    ("file-viewer-image", demo_files::file_viewer_image_scene),
    ("file-viewer-text", demo_files::file_viewer_text_scene),
    ("file-browser", demo_files::file_browser_scene),
    ("file-browser-active", demo_files::file_browser_active_scene),
    ("file-browser-grid", demo_files::file_browser_grid_scene),
    ("file-browser-menu", demo_files::file_browser_menu_scene),
    ("file-browser-empty", demo_files::file_browser_empty_scene),
    ("emoji-picker", demo::emoji_picker_scene),
    ("emoji-picker-search", demo::emoji_picker_search_scene),
    ("emoji-picker-skin-tones", demo::emoji_picker_skin_tones_scene),
    ("custom-emoji-messages", demo::custom_emoji_messages_scene),
    ("emoji-manager", demo::emoji_manager_scene),
    ("emoji-manager-add", demo::emoji_manager_add_scene),
    ("emoji-manager-alias", demo::emoji_manager_alias_scene),
    ("emoji-manager-empty", demo::emoji_manager_empty_scene),
    ("emoji-manager-readonly", demo::emoji_manager_readonly_scene),
    ("forwarded-message", demo::forwarded_message_scene),
    ("forward-dialog", demo::forward_dialog_scene),
    ("remind-submenu", demo::remind_submenu_scene),
    ("remind-dialog", demo::remind_dialog_scene),
    ("reminder-due", demo::reminder_due_scene),
    ("schedule-menu", demo::schedule_menu_scene),
    ("schedule-dialog", demo::schedule_dialog_scene),
    ("lists", |a| demo::lists_scene(a, "lists")),
    ("lists-empty", |a| demo::lists_scene(a, "lists-empty")),
    ("list-table", |a| demo::lists_scene(a, "list-table")),
    ("list-grouped", |a| demo::lists_scene(a, "list-grouped")),
    ("list-edit", |a| demo::lists_scene(a, "list-edit")),
    ("list-board", |a| demo::lists_scene(a, "list-board")),
    ("list-item", |a| demo::lists_scene(a, "list-item")),
    ("list-share", |a| demo::lists_scene(a, "list-share")),
    ("list-read-only", |a| demo::lists_scene(a, "list-read-only")),
    ("later-saved", demo::later_saved_scene),
    ("later-reminders", demo::later_reminders_scene),
    ("later-scheduled", demo::later_scheduled_scene),
    ("later-drafts", demo::later_drafts_scene),
    ("later-sent", demo::later_sent_scene),
    ("later-empty", demo::later_empty_scene),
    ("later-large-text", demo::later_large_text_scene),
    ("activity", demo::activity_scene),
    ("activity-unread", demo::activity_unread_scene),
    ("activity-loading", demo::activity_loading_scene),
    ("activity-empty", demo::activity_empty_scene),
    ("activity-error", demo::activity_error_scene),
    ("activity-large-text", demo::activity_large_text_scene),
    ("threads", demo::threads_scene),
    ("threads-loading", demo::threads_loading_scene),
    ("threads-empty", demo::threads_empty_scene),
    ("threads-error", demo::threads_error_scene),
    ("threads-large-text", demo::threads_large_text_scene),
    ("apps-list", demo::apps_list_scene),
    ("apps-loading", demo::apps_loading_scene),
    ("apps-empty", demo::apps_empty_scene),
    ("apps-error", demo::apps_error_scene),
    ("apps-no-permission", demo::apps_no_permission_scene),
    ("apps-form", demo::apps_form_scene),
    ("apps-tokens", demo::apps_tokens_scene),
    ("apps-webhooks", demo::apps_webhooks_scene),
    ("apps-webhook-form", demo::apps_webhook_form_scene),
    ("bot-profile", demo::bot_profile_scene),
    ("update-ready", demo::update_ready_scene),
    ("update-downloading", demo::update_downloading_scene),
    ("update-installing", demo::update_installing_scene),
    ("update-failed", demo::update_failed_scene),
    ("preferences-updates", demo::preferences_updates_scene),
];

/// The app with the demo in it, which is what snapshots and tests draw.
#[must_use]
pub fn spec() -> AppSpec<App> {
    AppSpec {
        min_size: Some(MIN_SIZE),
        scenes: SCENES,
        fonts: FONTS,
        families: ("Geist", "Geist Mono"),
        poll: Some(|app, now, tx| {
            let changed = crate::mcp::poll(app, tx);
            app.home.as_mut().and_then(|home| home.files.viewer.as_mut()).is_some_and(|viewer| viewer.zoom.poll(now, tx)) || changed
        }),
        on_key: Some(ui::on_key),
        ..AppSpec::new("Rivet", DEFAULT_SIZE, || demo::app(Backend::null()), ui::view)
    }
}

/// Gives the app's windows the Rivet logo, also when no package installed it.
///
/// On Windows, the logo comes from `rivet.exe`, where `build.rs` put it.
#[cfg(target_os = "windows")]
fn set_icon() {
    // The number that Rune's resource writer gives the icon.
    rune::set_app_icon_resource(1);
}

/// Gives the app's windows the Rivet logo, also when no package installed it.
#[cfg(not(target_os = "windows"))]
fn set_icon() {
    // macOS wants a margin around the tile in the Dock, and the full logo has it.
    #[cfg(target_os = "macos")]
    let logo = include_bytes!("../../../docs/assets/logo-flat.png").as_slice();
    #[cfg(not(target_os = "macos"))]
    let logo = include_bytes!("../../../packaging/icons/256.png").as_slice();
    if let Err(error) = rune::set_app_icon(logo) {
        tracing::warn!(%error, "couldn't set the window's icon");
    }
}

/// Parsed command-line options for a desktop launch.
#[derive(Debug, Default, PartialEq, Eq)]
struct LaunchOptions {
    /// Start in offline demo mode (`--demo`); skips single-instance locking and live services.
    demo: bool,
    /// Start quietly without opening the window when a system tray is available (`--background`).
    background: bool,
    /// Optional validated profile name (`--profile <name>` or `RIVET_PROFILE`).
    profile: Option<String>,
    /// Validated `rivet://` link passed on the command line, if any.
    initial_link: Option<DesktopLink>,
    /// `true` when a `rivet://` argument was passed but rejected by [`DesktopLink::parse`].
    invalid_link: bool,
}

impl LaunchOptions {
    /// Parses process arguments (excluding `argv[0]`) and optional `RIVET_PROFILE`.
    fn parse(args: impl IntoIterator<Item = String>, env_profile: Option<String>) -> Self {
        let mut opts = Self::default();
        if let Some(raw) = env_profile
            && let Some(valid) = instance::validate_profile_name(raw.trim())
        {
            opts.profile = Some(valid.to_owned());
        }
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            if arg == "--demo" {
                opts.demo = true;
            } else if arg == BACKGROUND_ARG {
                opts.background = true;
            } else if arg == "--profile" {
                if let Some(value) = iter.next()
                    && let Some(valid) = instance::validate_profile_name(value.trim())
                {
                    opts.profile = Some(valid.to_owned());
                }
            } else if let Some(value) = arg.strip_prefix("--profile=") {
                if let Some(valid) = instance::validate_profile_name(value.trim()) {
                    opts.profile = Some(valid.to_owned());
                }
            } else if arg.get(..SCHEME.len() + 3).is_some_and(|p| p.eq_ignore_ascii_case("rivet://"))
                && opts.initial_link.is_none()
                && !opts.invalid_link
            {
                match DesktopLink::parse(&arg) {
                    Some(link) => opts.initial_link = Some(link),
                    None => opts.invalid_link = true,
                }
            }
        }
        opts
    }
}

/// Forwards handoffs in arrival order once the window can accept updates.
async fn forward_launches(mut launches: tokio::sync::mpsc::UnboundedReceiver<IncomingLaunch>, mut deliver: impl FnMut(IncomingLaunch)) {
    while let Some(launch) = launches.recv().await {
        deliver(launch);
    }
}

/// Opens the window, and returns when it's closed.
///
/// # Panics
///
/// Never in practice: only if a log filter that's fixed in the code couldn't be parsed.
pub fn run() {
    // Decide before Rune, diagnostics, preferences, or the keychain can start.
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "mcp") {
        return crate::mcp::bridge(std::env::args().skip(2));
    }
    let filter = tracing_subscriber::EnvFilter::try_from_env("RIVET_LOG")
        .unwrap_or_else(|_| "warn,rivet=info".into())
        // Anthropic's SDK can log whole requests, which hold the text of a draft. The longest matching
        // name wins, so this stays off also with `RIVET_LOG=trace`.
        .add_directive("anthropic::http::body=off".parse().expect("the directive is fixed and valid"));
    let logging = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr);
    let diagnostics = saved::diagnostics_port();
    if diagnostics.is_some() {
        logging.json().init();
        tracing::info!("opening window");
    } else {
        logging.init();
    }

    let opts = LaunchOptions::parse(std::env::args().skip(1), std::env::var("RIVET_PROFILE").ok());
    let chrome = Chrome { full_size_content: true, traffic_lights: Some((16.0, 25.0)), drag_regions: true };
    // Snapshots and demo runs do not take part in single-instance locking, autostart, or updates.
    if rune::is_headless() || opts.demo {
        return rune::App::new(spec()).tab_visits_controls(true).chrome(chrome).run();
    }

    rune::set_app_id(APP_ID);
    rune::url_schemes([SCHEME]);
    set_icon();

    // A diagnostic session starts signed out and never replaces the developer's saved workspace.
    let folder = if diagnostics.is_some() { None } else { saved::folder_for_profile(opts.profile.as_deref()) };

    // The backend and notifier need a shared slot before Rune creates the window handle.
    let window: crate::backend::Window = Arc::new(OnceLock::new());
    // The listener can acknowledge a launch before Rune has a handle. One receiver keeps
    // startup handoffs in order with later arrivals, without a race at window creation.
    let (incoming_tx, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
    let single_instance: Arc<Mutex<Option<SingleInstance>>> = Arc::new(Mutex::new(None));
    if diagnostics.is_none()
        && let Some(profile_dir) = folder.as_deref()
    {
        let ipc_dir = instance::instance_folder(profile_dir);
        let launch_payload = IncomingLaunch { link: opts.initial_link.clone(), activation_token: instance::env_activation_token() };
        match instance::acquire_in(&ipc_dir, launch_payload, move |incoming| {
            let _ = incoming_tx.send(incoming);
        }) {
            Ok(Acquire::HandedOff) => return,
            Ok(Acquire::Primary(guard)) => {
                *single_instance.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(guard);
            }
            Err(error) => {
                tracing::warn!(%error, "couldn't initialize single-instance channel; continuing");
            }
        }
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "couldn't start the background runtime");
            std::process::exit(1);
        }
    };

    let path = folder.as_ref().map(|dir| dir.join("state.json"));
    let cache_dir = folder.as_ref().map(|dir| dir.join("cache"));
    let updates_dir = folder.as_deref().map(saved::updates_folder);
    let agents = crate::mcp::Agents::load(folder.as_ref().map(|dir| dir.join("agents.json")));
    let prefs_path = folder.map(|dir| dir.join("preferences.json"));
    // Read the small preferences file once before the window opens so the native window chrome and
    // first frame start in the user's chosen light/dark mode without flashing. All saves after
    // start run on a background `Saver` thread, and `state.json` loads in the background.
    let preferences = prefs_path.as_deref().map(saved::load_preferences).unwrap_or_default();
    let initial_scheme = preferences.appearance.color_scheme();
    // Holds the live native `WindowHandle` once Rune creates the window, for taskbar/Dock badges.
    let window_handle: Arc<Mutex<Option<WindowHandle>>> = Arc::new(Mutex::new(None));
    let notifier = SystemNotifier::start(runtime.handle().clone(), Arc::clone(&window), Arc::clone(&window_handle));
    let start_in_background = opts.background && notifier.has_tray() && opts.initial_link.is_none() && !opts.invalid_link;
    let backend = Backend::live(runtime.handle().clone(), Arc::clone(&window));
    // `move` transfers paths, preferences, and `backend` into the init closure because it runs inside Rune later.
    // Disk IO stays off the UI thread once the window opens: `resume` loads `state.json` in the background,
    // and both `SavedState` and `Preferences` save through background `Saver` threads.
    let window_slot = Arc::clone(&window_handle);
    let badge_window = Arc::clone(&window);
    let relaunch_instance = Arc::clone(&single_instance);
    let initial_link = opts.initial_link;
    let invalid_link = opts.invalid_link;
    let mcp_runtime = runtime.handle().clone();
    let mcp_window = Arc::clone(&window);
    let mut app = spec()
        .with_init(move || {
            let now = Timestamp::now();
            let mut app = App::new(backend, SavedState::new(), now, TimeZone::system());
            app.preferences = preferences;
            app.agents = agents;
            if diagnostics.is_none() {
                app.mcp = Some(crate::mcp::Service::start(mcp_runtime, mcp_window, app.preferences.mcp));
            }
            if let Some(port) = diagnostics {
                app.sign_in.server = rune::TextEdit::new(format!("127.0.0.1:{port}"));
            }
            if let Some(path) = path {
                app.configure_saved(path);
            }
            if let Some(cache_dir) = cache_dir {
                app.configure_cache(cache_dir);
            }
            if let Some(prefs_path) = prefs_path {
                app.configure_preferences(prefs_path);
            }
            app.set_notifier(Box::new(notifier));
            app.set_autostart_backend(Arc::new(SystemLoginStart::new(opts.profile.as_deref())));
            if diagnostics.is_none() {
                app.updates.configure(UpdateConfig::from_build(), InstallKind::detect(), updates_dir, now);
                app.updates.profile = opts.profile;
                app.updates.set_before_relaunch(Arc::new(move || {
                    if let Some(mut guard) = relaunch_instance.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                        guard.release();
                    }
                }));
            }
            if let Some(link) = initial_link {
                app.open_desktop_link(link, None);
            } else if invalid_link {
                app.toast_error("That Rivet link isn't valid.");
            }
            app
        })
        .tab_visits_controls(true)
        .on_window(move |win| {
            *window_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(win.clone());
            if let Some(handle) = badge_window.get() {
                handle.update(|s, tx| {
                    s.sync_notifications_shell();
                    s.sync_title(tx);
                });
            }
        })
        .on_focus(|s, focused, tx| {
            s.focused = focused;
            if focused {
                s.recheck_tools();
            }
            s.changed();
            s.sync_title(tx);
        })
        .on_open_url(|s, url, tx| s.open_external_url(url, tx))
        .on_quit_request(|s, _| {
            if s.canvases.dirty() {
                s.canvases.ask(crate::canvases::Dialog::Quit);
                rune::QuitResponse::Defer
            } else {
                rune::QuitResponse::Quit
            }
        })
        .on_quit(|s, _| s.flush_save());
    if diagnostics.is_some() {
        app = crate::profile::observe(app, runtime.handle());
    }
    if start_in_background {
        // Start quietly in the system tray when launched at login with `--background`.
        app = app.windowless();
    }
    let handle = app.handle();
    handle.set_color_scheme(initial_scheme);
    #[cfg(target_os = "windows")]
    if diagnostics.is_none() {
        // Register per-user `HKCU\Software\Classes\rivet` so `rivet://` links open Rivet even from
        // the portable Windows zip. Untested on live Windows because CI runs on Linux.
        let reg = handle.register_url_scheme(SCHEME);
        runtime.spawn(async move {
            let _ = reg.await;
        });
    }
    // Clone `handle` so the spawned clock task can own a `'static` copy while `handle` stays here.
    let clock = handle.clone();
    // Nothing else sets it, so it's always empty here.
    let _ = window.set(handle.clone());
    // The window must exist before an answer can reach it, so this runs as its first update.
    handle.update(|s, tx| {
        s.resume();
        s.refresh_autostart();
        s.sync_title(tx);
    });
    runtime.spawn(forward_launches(incoming_rx, move |incoming| {
        match incoming.activation_token.as_deref() {
            Some(token) => handle.activate(token),
            None => handle.open(),
        }
        if let Some(link) = incoming.link {
            handle.update(move |s, tx| s.open_desktop_link(link, Some(tx)));
        }
    }));
    runtime.spawn(async move {
        let mut seconds = tokio::time::interval(Duration::from_secs(1));
        loop {
            seconds.tick().await;
            clock.update(|s, tx| {
                s.tick(Timestamp::now());
                s.sync_title(tx);
            });
        }
    });

    // A draft must not stay in Antigravity's history because Rivet quit too early the last time.
    if diagnostics.is_none() {
        runtime.spawn(providers::clean_up());
    }

    app.chrome(chrome).run();
    // Release the single-instance lock before shutdown completes.
    if let Some(mut guard) = single_instance.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
        guard.release();
    }
    // Calls may be on their way; nothing they're doing is worth waiting for.
    runtime.shutdown_background();
}

#[cfg(test)]
mod tests {
    //! Startup handoffs and profile selection without a native window.

    use super::*;

    /// A handoff can arrive before Rune creates the window or after it starts listening.
    #[tokio::test]
    async fn handoffs_wait_for_the_window_in_order() {
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        let link = DesktopLink::Workspace(rivet_core::links::RivetLink::Workspace { workspace: rivet_core::WorkspaceId::new() });
        send.send(IncomingLaunch { link: Some(link.clone()), activation_token: None }).unwrap();
        send.send(IncomingLaunch { link: None, activation_token: None }).unwrap();
        drop(send);
        let mut seen = Vec::new();
        forward_launches(receive, |launch| seen.push(launch.link)).await;
        assert_eq!(seen, [Some(link), None]);
    }

    /// Both environment and command line profiles survive a restart.
    #[test]
    fn restart_uses_resolved_profile() {
        for (args, expected) in [(vec![], "home"), (vec!["--profile".to_owned(), "work".to_owned()], "work")] {
            let opts = LaunchOptions::parse(args, Some("home".into()));
            let command = crate::updater::relaunch_command(std::path::Path::new("rivet"), opts.profile.as_deref());
            assert_eq!(command.get_args().collect::<Vec<_>>(), ["--profile", expected]);
        }
    }
}
