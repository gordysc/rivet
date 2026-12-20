//! The General section of Preferences (start at login, version, and signed updates) and the quiet
//! sidebar update notice.

use rune::{El, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Progress, SegmentedControl, Switch};

use crate::app::App;
use crate::autostart::LoginStartStatus;
use crate::preferences::Section;
use crate::ui::{settings, time, widgets};
use crate::updater::{CURRENT_VERSION, InstallKind, UpdateChannel, UpdateStatus};
use crate::{icons, theme};

/// Draws the General section of the Preferences dialog: start at login, app version, and (when
/// this build is configured with update settings) signed updates.
pub fn view(app: &App, k: &Kit) -> El {
    let mut body = col().w_full().padding(18.0).gap(12.0);

    body = body.child(autostart_block(app, k)).child(settings::divider(k)).child(version_and_updates_block(app, k));

    body
}

/// Draws the Start at login setting row reflecting the real OS state.
fn autostart_block(app: &App, k: &Kit) -> El {
    let status = &app.autostart.status;
    let enabled = status.is_enabled();
    let description = match status {
        LoginStartStatus::Checking => "Checking your system startup settings…".to_owned(),
        LoginStartStatus::Enabled | LoginStartStatus::Disabled => {
            "Starts only this Rivet profile when you sign in to this computer.".to_owned()
        }
        LoginStartStatus::NeedsApproval => "Turned off in your system's startup settings. Allow Rivet there to start at login.".to_owned(),
        LoginStartStatus::Unavailable(reason) => reason.clone(),
    };

    let mut controls = row().gap(8.0).center_y().flex_wrap();
    if *status == LoginStartStatus::NeedsApproval && app.autostart.supports_system_settings() {
        controls = controls
            .child(widgets::secondary(k, "Open settings", |s: &mut App| s.open_autostart_settings()).key("pref-autostart-open-settings"));
    }
    controls = controls.child(
        Switch::new(enabled)
            .key("pref-start-at-login")
            .label("Start at login")
            .hide_label()
            .disabled(app.autostart.busy || !status.is_toggleable())
            .on_toggle(|s: &mut App| s.toggle_autostart())
            .build(k),
    );

    let mut block = col().w_full().gap(10.0).child(settings::setting_row(k, "Start at login", &description, controls));
    if let Some(reason) = &app.autostart.error {
        block = block.child(widgets::problem(k, reason).key("pref-autostart-error"));
    }
    block
}

/// Draws the current app version and, when updates are configured in this build, the update
/// controls, channel selector, last-checked status, and actions.
fn version_and_updates_block(app: &App, k: &Kit) -> El {
    let version_readout = text(format!("Rivet {CURRENT_VERSION}")).key("pref-app-version").font(k.ty.ui_medium).color(k.c.text_base);

    let mut section = col().w_full().gap(12.0);
    if !app.updates.is_configured() {
        return section.child(settings::setting_row(k, "Version", "Current desktop app version.", version_readout));
    }

    let auto_switch = Switch::new(app.preferences.auto_updates)
        .key("pref-auto-updates")
        .label("Automatic updates")
        .hide_label()
        .on_toggle(|s: &mut App| s.toggle_auto_updates())
        .build(k);

    let channel_picker = SegmentedControl::new(&["Stable", "Beta"], Some(app.preferences.update_channel.index()))
        .key("pref-update-channel")
        .label("Update channel")
        .segment_key(0, "update-channel-stable")
        .segment_key(1, "update-channel-beta")
        .fit()
        .on_pick(|s: &mut App, index, _| s.set_update_channel(UpdateChannel::from_index(index)))
        .build(k);

    section = section
        .child(settings::setting_row(k, "Version", &install_description(&app.updates.install_kind), version_readout))
        .child(settings::divider(k))
        .child(settings::setting_row(
            k,
            "Automatic updates",
            "Check for signed updates at start and about every 6 hours. Requests include no personal data.",
            auto_switch,
        ))
        .child(settings::divider(k))
        .child(settings::setting_row(
            k,
            "Release channel",
            "Stable gets tested releases. Beta gets early builds before they reach everyone.",
            channel_picker,
        ))
        .child(settings::divider(k))
        .child(update_status_card(app, k));

    section
}

/// Describes how updates are delivered for `kind`.
fn install_description(kind: &InstallKind) -> String {
    match kind {
        InstallKind::AppImage(_) | InstallKind::UserBinary(_) => {
            "Signed updates download in the background and install when you restart.".into()
        }
        InstallKind::SystemPackage => "Managed by your system's package manager.".into(),
        InstallKind::ManualDownload => "Signed checks notify you here and link to the download page.".into(),
    }
}

/// Draws the bordered status card inside Preferences showing check status, last check time,
/// download progress, errors, and primary actions.
fn update_status_card(app: &App, k: &Kit) -> El {
    let last_checked_text = match app.updates.last_checked {
        Some(at) => format!("Last checked {}.", time::ago(at, app.now, &app.zone)),
        None => "Not checked yet.".to_owned(),
    };

    let busy = matches!(app.updates.status, UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. });
    let mut card =
        col().key("pref-update-card").w_full().padding(14.0).gap(10.0).radius(k.radius.lg).fill(k.c.layer_01).border(1.0, k.c.border_weak);

    match &app.updates.status {
        UpdateStatus::Disabled | UpdateStatus::Idle => {
            card = card.child(status_line(k, &icons::INFO, k.c.icon_muted, "Ready to check for updates."));
        }
        UpdateStatus::Checking => {
            card = card.child(widgets::busy(k, "Checking for updates…").key("pref-update-checking"));
        }
        UpdateStatus::UpToDate => {
            card = card.child(status_line(k, &icons::CHECK, k.c.text_accent, "Rivet is up to date."));
        }
        UpdateStatus::Downloading { version, downloaded, total } => {
            let frac = download_fraction(*downloaded, *total);
            let pct = (frac * 100.0).round() as u32;
            card = card
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(icon(&icons::DOWNLOAD, k.text_size(16.0)).color(k.c.text_accent).a11y_hidden())
                        .child(
                            text(format!("Downloading Rivet {version}… {pct}%"))
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base)
                                .wrap()
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(
                            text(format!("{} of {}", format_megabytes(*downloaded), format_megabytes(*total)))
                                .font(k.ty.small)
                                .color(k.c.text_muted),
                        ),
                )
                .child(
                    Progress::new(Some(frac))
                        .height(4.0)
                        .color(theme::tokens(k).copper)
                        .track_color(k.c.layer_03)
                        .build(k)
                        .label(format!("Downloading Rivet {version}"))
                        .key("pref-update-progress"),
                );
        }
        UpdateStatus::Installing { version } => {
            card = card.child(widgets::busy(k, &format!("Installing Rivet {version}…")).key("pref-update-installing"));
        }
        UpdateStatus::ReadyToInstall { version, .. } => {
            card = card.child(status_line(
                k,
                &icons::DOWNLOAD,
                k.c.text_accent,
                &format!("Rivet {version} is verified and ready to install."),
            ));
        }
        UpdateStatus::ManualAvailable { version, .. } => {
            card = card.child(status_line(
                k,
                &icons::DOWNLOAD,
                k.c.text_accent,
                &format!("Rivet {version} is available on the download page."),
            ));
        }
        UpdateStatus::SystemPackageAvailable { version } => {
            card = card.child(status_line(
                k,
                &icons::INFO,
                k.c.text_accent,
                &format!("Rivet {version} is available. Update it with your system's package manager."),
            ));
        }
        UpdateStatus::Failed { message } => {
            card = card.child(widgets::problem(k, message).key("pref-update-error"));
        }
    }

    let mut actions = row().w_full().gap(8.0).flex_wrap().center_y().child(
        text(last_checked_text)
            .key("pref-update-last-checked")
            .font(k.ty.text_small)
            .color(k.c.text_muted)
            .wrap()
            .grow(1.0)
            .min_w(k.text_size(140.0).min(200.0)),
    );

    match &app.updates.status {
        UpdateStatus::ReadyToInstall { .. } => {
            actions =
                actions.child(widgets::primary(k, "Restart to update", |s: &mut App| s.restart_to_update()).key("pref-update-restart"));
        }
        UpdateStatus::ManualAvailable { download_page, .. } => {
            let url = download_page.clone();
            actions = actions.child(
                widgets::primary(k, "Open download page", move |s: &mut App, tx: &mut Tx| {
                    if tx.open_url(&url).is_err() {
                        s.toast_error("Couldn't open the download page in your browser.");
                    }
                })
                .key("pref-update-download-page"),
            );
        }
        _ => {}
    }

    actions = actions.child(
        Button::new(if matches!(app.updates.status, UpdateStatus::Failed { .. }) { "Try again" } else { "Check now" })
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .disabled(busy)
            .on_press(|s: &mut App| s.check_for_updates(true))
            .build(k)
            .key("pref-update-check-now"),
    );

    card.child(actions)
}

/// Draws one quiet icon + sentence status line inside [`update_status_card`].
fn status_line(k: &Kit, glyph: &'static rune::Icon, color: rune::Color, message: &str) -> El {
    row()
        .w_full()
        .gap(8.0)
        .items_start()
        .role("status")
        .child(icon(glyph, k.text_size(16.0)).color(color).a11y_hidden())
        .child(text(message.to_owned()).font(k.ty.ui).color(k.c.text_base).wrap().grow(1.0).min_w(0.0))
}

/// Shows update progress, available releases, and errors in the sidebar footer.
///
/// Returns `None` when updates are off, up to date, idle, or dismissed.
#[must_use]
pub fn sidebar_notice(app: &App, k: &Kit) -> Option<El> {
    if !app.updates.shows_sidebar_notice() {
        return None;
    }

    let dismiss = IconButton::new(&icons::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label("Dismiss update notice")
        .help("Dismiss")
        .on_press(|s: &mut App| s.dismiss_update_notice())
        .build(k)
        .key("update-notice-dismiss");

    let card = col()
        .key("update-notice")
        .w_full()
        .padding(10.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .role("status");

    match &app.updates.status {
        UpdateStatus::Downloading { version, downloaded, total } => {
            let frac = download_fraction(*downloaded, *total);
            let pct = (frac * 100.0).round() as u32;
            Some(
                card.child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(icon(&icons::DOWNLOAD, k.text_size(14.0)).color(k.c.text_accent).a11y_hidden())
                        .child(
                            text(format!("Downloading {version}"))
                                .font(k.ty.small_medium)
                                .color(k.c.text_base)
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(text(format!("{pct}%")).font(k.ty.small).color(k.c.text_muted)),
                )
                .child(
                    Progress::new(Some(frac))
                        .height(3.0)
                        .color(theme::tokens(k).copper)
                        .track_color(k.c.layer_03)
                        .build(k)
                        .label(format!("Downloading Rivet {version}"))
                        .key("update-notice-progress"),
                ),
            )
        }
        UpdateStatus::Installing { version } => {
            Some(card.child(widgets::busy(k, &format!("Installing {version}…")).key("update-notice-installing")))
        }
        UpdateStatus::ReadyToInstall { version, .. } => Some(
            card.child(
                row()
                    .w_full()
                    .gap(6.0)
                    .center_y()
                    .child(icon(&icons::DOWNLOAD, k.text_size(14.0)).color(k.c.text_accent).a11y_hidden())
                    .child(
                        text(format!("Rivet {version} is ready")).font(k.ty.small_medium).color(k.c.text_base).wrap().grow(1.0).min_w(0.0),
                    )
                    .child(dismiss),
            )
            .child(
                row().w_full().gap(6.0).flex_wrap().center_y().child(
                    Button::new("Restart to update")
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut App| s.restart_to_update())
                        .build(k)
                        .key("update-notice-restart"),
                ),
            ),
        ),
        UpdateStatus::ManualAvailable { version, download_page } => {
            let url = download_page.clone();
            Some(
                card.child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(icon(&icons::DOWNLOAD, k.text_size(14.0)).color(k.c.text_accent).a11y_hidden())
                        .child(
                            text(format!("Rivet {version} is available"))
                                .font(k.ty.small_medium)
                                .color(k.c.text_base)
                                .wrap()
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(dismiss),
                )
                .child(
                    row().w_full().gap(6.0).flex_wrap().center_y().child(
                        Button::new("Open download page")
                            .variant(ButtonVariant::Neutral)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut App, tx: &mut Tx| {
                                if tx.open_url(&url).is_err() {
                                    s.toast_error("Couldn't open the download page in your browser.");
                                }
                            })
                            .build(k)
                            .key("update-notice-download"),
                    ),
                ),
            )
        }
        UpdateStatus::Failed { message } => Some(
            card.child(
                row()
                    .w_full()
                    .gap(6.0)
                    .center_y()
                    .child(icon(&icons::ALERT, k.text_size(14.0)).color(k.c.danger.icon).a11y_hidden())
                    .child(text("Update failed").font(k.ty.small_medium).color(k.c.danger.fg).wrap().grow(1.0).min_w(0.0))
                    .child(dismiss),
            )
            .child(text(message.clone()).font(k.ty.small).color(k.c.text_muted).wrap())
            .child(
                row()
                    .w_full()
                    .gap(6.0)
                    .flex_wrap()
                    .center_y()
                    .child(
                        Button::new("Try again")
                            .variant(ButtonVariant::Neutral)
                            .control_size(ControlSize::Small)
                            .on_press(|s: &mut App| s.check_for_updates(true))
                            .build(k)
                            .key("update-notice-retry"),
                    )
                    .child(
                        Button::new("Updates")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(|s: &mut App| s.open_preferences(Section::General))
                            .build(k)
                            .key("update-notice-details"),
                    ),
            ),
        ),
        _ => None,
    }
}

/// Computes clamped download progress in `0.0..=1.0`.
fn download_fraction(downloaded: u64, total: u64) -> f32 {
    if total == 0 { 0.0 } else { (downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32 }
}

/// Formats a byte count cleanly in megabytes for download progress readouts.
fn format_megabytes(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    format!("{mb:.1} MB")
}
