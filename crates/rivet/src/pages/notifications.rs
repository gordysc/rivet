//! The Notifications section of Preferences: notification rules, keywords, previews, sound, and
//! Do Not Disturb pauses and daily schedules.

use jiff::SignedDuration;
use rivet_core::notify::{Level, MAX_KEYWORD_LEN, MAX_KEYWORDS};
use rune::{El, Key, Mods, TextStyle, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, RadioGroup, RadioItem, Switch, TextInput};

use crate::app::App;
use crate::icons;
use crate::notifications::{ALL_WEEKDAYS, pause_summary, weekday_full, weekday_short};
use crate::notifier::Availability;
use crate::theme;
use crate::ui::{settings, widgets};

/// Draws the Notifications section inside the Preferences dialog.
pub fn view(app: &App, k: &Kit) -> El {
    let mut body = col().w_full().padding(20.0).gap(16.0);

    if let Some(banner) = availability_banner(app, k) {
        body = body.child(banner);
    }

    let Some(home) = &app.home else {
        return body.child(
            row()
                .key("pref-notify-signed-out")
                .w_full()
                .padding(14.0)
                .gap(10.0)
                .center_y()
                .radius(k.radius.lg)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .child(icon(&icons::INFO, k.text_size(16.0)).color(k.c.icon_muted).a11y_hidden())
                .child(
                    text("Sign in to a workspace to manage your notification preferences.")
                        .font(k.ty.ui)
                        .color(k.c.text_muted)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    };

    let me = home.store.me();
    let prefs = home.store.notifications();

    if let Some(paused) = pause_summary(me, app.now, &app.zone) {
        let can_resume = me.paused_until.is_some_and(|until| app.now < until);
        body = body.child(paused_banner(k, &paused, can_resume));
    }

    let level_choices = RadioGroup::new()
        .key("pref-notify-level")
        .label("Notify me about")
        .hide_label()
        .item(
            RadioItem::new("All new messages", prefs.level == Level::All)
                .key("pref-notify-level-all")
                .description("Notify for every new message in channels you belong to.")
                .on_select(|s: &mut App| s.set_notification_level(Level::All)),
        )
        .item(
            RadioItem::new("Direct messages, mentions and keywords", prefs.level == Level::Mentions)
                .key("pref-notify-level-mentions")
                .description("Only when someone messages you directly, mentions you, or matches a keyword.")
                .on_select(|s: &mut App| s.set_notification_level(Level::Mentions)),
        )
        .item(
            RadioItem::new("Nothing", prefs.level == Level::Nothing)
                .key("pref-notify-level-nothing")
                .description("Stay quiet across this workspace unless a channel overrides it.")
                .on_select(|s: &mut App| s.set_notification_level(Level::Nothing)),
        )
        .build(k);

    let thread_replies = prefs.thread_replies;
    let thread_switch = Switch::new(thread_replies)
        .key("pref-notify-threads")
        .label("Thread replies")
        .hide_label()
        .on_toggle(move |s: &mut App| s.set_notification_thread_replies(!thread_replies))
        .build(k);

    let show_preview = prefs.show_preview;
    let preview_switch = Switch::new(show_preview)
        .key("pref-notify-preview")
        .label("Show message text")
        .hide_label()
        .on_toggle(move |s: &mut App| s.set_notification_show_preview(!show_preview))
        .build(k);

    let sound_on = prefs.sound;
    let sound_control = row()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(widgets::quiet(k, "Test", |s: &mut App| s.test_notification_sound()).key("pref-notify-sound-test"))
        .child(
            Switch::new(sound_on)
                .key("pref-notify-sound")
                .label("Notification sound")
                .hide_label()
                .on_toggle(move |s: &mut App| s.set_notification_sound(!sound_on))
                .build(k),
        );

    body.child(settings::setting_block(
        k,
        "Notify me about",
        "Your default across this workspace. Individual channels can override this from the sidebar menu.",
        level_choices,
    ))
    .child(settings::divider(k))
    .child(settings::setting_row(k, "Thread replies", "Notify about new replies in threads you follow.", thread_switch))
    .child(settings::divider(k))
    .child(keywords_section(app, k, &prefs.keywords))
    .child(settings::divider(k))
    .child(settings::setting_row(k, "Show message text", "Include a preview of the message in desktop notifications.", preview_switch))
    .child(settings::divider(k))
    .child(settings::setting_row(
        k,
        "Notification sound",
        "Play a short chime when a notification arrives. Stays silent while paused.",
        sound_control,
    ))
    .child(settings::divider(k))
    .child(dnd_pause_section(app, k, me.paused_until.is_some_and(|until| app.now < until)))
    .child(settings::divider(k))
    .child(dnd_schedule_section(app, k, me.dnd_schedule.is_some(), me.time_zone.as_deref()))
}

/// Draws a status card when desktop notifications are unavailable or blocked in OS settings.
fn availability_banner(app: &App, k: &Kit) -> Option<El> {
    match app.notifications.availability {
        Availability::Available | Availability::Checking => None,
        Availability::Unavailable => Some(
            row()
                .key("pref-notify-unavailable")
                .w_full()
                .padding(12.0)
                .gap(10.0)
                .items_start()
                .radius(k.radius.lg)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .role("status")
                .child(icon(&icons::INFO, k.text_size(16.0)).color(k.c.icon_muted).a11y_hidden())
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(text("Desktop notifications aren't available").font(k.ty.ui_medium).color(k.c.text_base).wrap())
                        .child(
                            text("No notification service answered on this computer. Rivet still shows unread counts in the window.")
                                .font(k.ty.text_small)
                                .color(k.c.text_muted)
                                .wrap(),
                        ),
                ),
        ),
        Availability::Denied => {
            let mut content = col()
                .grow(1.0)
                .min_w(0.0)
                .gap(6.0)
                .child(text("Desktop notifications are blocked").font(k.ty.ui_medium).color(k.c.text_base).wrap())
                .child(
                    text("Allow notifications for Rivet in your system settings to receive desktop alerts.")
                        .font(k.ty.text_small)
                        .color(k.c.text_muted)
                        .wrap(),
                );
            if app.notifications.supports_system_settings() {
                content = content.child(
                    row().pt(2.0).child(
                        widgets::secondary(k, "Open system settings", |s: &mut App| s.open_system_notification_settings())
                            .key("pref-notify-open-os-settings"),
                    ),
                );
            }
            Some(
                row()
                    .key("pref-notify-denied")
                    .w_full()
                    .padding(12.0)
                    .gap(10.0)
                    .items_start()
                    .radius(k.radius.lg)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.danger.fg.alpha(0.35))
                    .role("alert")
                    .child(icon(&icons::ALERT, k.text_size(16.0)).color(k.c.danger.icon).a11y_hidden())
                    .child(content),
            )
        }
    }
}

/// Draws the active Do Not Disturb status banner with an optional "Resume" action.
fn paused_banner(k: &Kit, summary: &str, can_resume: bool) -> El {
    let mut card = row()
        .key("pref-notify-paused-banner")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(10.0)
        .flex_wrap()
        .center_y()
        .radius(k.radius.lg)
        .fill(theme::tokens(k).mention)
        .border(1.0, k.c.border_base)
        .role("status")
        .child(icon(&icons::BELL_OFF, k.text_size(16.0)).color(k.c.text_accent).a11y_hidden())
        .child(text(summary.to_owned()).font(k.ty.ui_medium).color(k.c.text_base).wrap().grow(1.0).min_w(k.text_size(160.0)));
    if can_resume {
        card = card.child(widgets::secondary(k, "Resume", |s: &mut App| s.resume_notifications()).key("dnd-resume-banner"));
    }
    card
}

/// Draws the keywords add form, validation error, and removable keyword chips.
fn keywords_section(app: &App, k: &Kit, keywords: &[String]) -> El {
    let at_limit = keywords.len() >= MAX_KEYWORDS;
    let field = TextInput::new(&app.notifications.keyword_input)
        .label("Add a keyword")
        .placeholder(if at_limit { "Keyword limit reached" } else { "Add a word or phrase" })
        .width(None)
        .disabled(at_limit)
        .on_edit(App::notification_keyword_input)
        .on_submit(|s: &mut App, _| s.add_notification_keyword())
        .build(k)
        .key("pref-keyword-input")
        .on_key_preview(escape_closes_top);

    let add_btn = Button::new("Add")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .disabled(at_limit)
        .on_press(|s: &mut App| s.add_notification_keyword())
        .build(k)
        .h(k.text_size(30.0))
        .key("pref-keyword-add");

    let mut content = col().w_full().gap(10.0).child(
        row().w_full().gap(8.0).flex_wrap().items_end().child(field.grow(1.0).min_w(k.text_size(180.0).min(260.0)).w(0.0)).child(add_btn),
    );

    if let Some(error) = &app.notifications.keyword_error {
        content = content.child(widgets::problem(k, error).key("pref-keyword-error"));
    }

    if !keywords.is_empty() {
        let mut chips = row().key("pref-keyword-list").w_full().gap(6.0).flex_wrap();
        for (index, word) in keywords.iter().enumerate() {
            let remove = IconButton::new(&icons::CLOSE)
                .control_size(ControlSize::Small)
                .variant(IconButtonVariant::GhostMuted)
                .label(format!("Remove keyword {word}"))
                .help("Remove")
                .on_press(move |s: &mut App| s.remove_notification_keyword(index))
                .build(k)
                .key(format!("pref-keyword-remove-{index}"));
            let chip = row()
                .key(format!("pref-keyword-{index}"))
                .pl(10.0)
                .pr(4.0)
                .py(3.0)
                .gap(4.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_02)
                .border(1.0, k.c.border_weak)
                .child(text(word.clone()).font(k.ty.small_medium).color(k.c.text_base))
                .child(remove);
            chips = chips.child(chip);
        }
        content = content.child(chips).child(
            text(format!("{} of {MAX_KEYWORDS} keywords", keywords.len()))
                .key("pref-keyword-count")
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    }

    settings::setting_block(
        k,
        "Keywords",
        &format!(
            "Notify when someone writes these words or phrases in readable text. Up to {MAX_KEYWORDS} keywords, {MAX_KEYWORD_LEN} characters each."
        ),
        content,
    )
}

/// Draws the quick "Do not disturb now" pause actions and optional inline custom pause form.
fn dnd_pause_section(app: &App, k: &Kit, has_explicit_pause: bool) -> El {
    let mut actions = row()
        .key("dnd-quick-actions")
        .w_full()
        .gap(8.0)
        .flex_wrap()
        .center_y()
        .child(
            widgets::secondary(k, "30 minutes", |s: &mut App| s.pause_notifications_for(SignedDuration::from_mins(30)))
                .key("dnd-pause-30m"),
        )
        .child(widgets::secondary(k, "1 hour", |s: &mut App| s.pause_notifications_for(SignedDuration::from_hours(1))).key("dnd-pause-1h"))
        .child(widgets::secondary(k, "Until tomorrow", |s: &mut App| s.pause_notifications_until_tomorrow()).key("dnd-pause-tomorrow"))
        .child(widgets::secondary(k, "Custom…", |s: &mut App, tx: &mut Tx| s.toggle_custom_pause(tx)).key("dnd-pause-custom"));

    if has_explicit_pause {
        actions = actions.child(widgets::quiet(k, "Resume", |s: &mut App| s.resume_notifications()).key("dnd-resume"));
    }

    let mut content = col().w_full().gap(10.0).child(actions);

    if app.notifications.custom_pause_open {
        let custom_field = TextInput::new(&app.notifications.custom_pause_input)
            .label("Pause until")
            .placeholder("e.g. 2h, 45m, or 17:30")
            .width(None)
            .on_edit(App::dnd_custom_input)
            .on_submit(|s: &mut App, _| s.submit_custom_pause())
            .build(k)
            .key("dnd-custom-input")
            .on_key_preview(escape_closes_top);

        let mut form = col().key("dnd-custom-form").w_full().gap(8.0).child(
            row()
                .w_full()
                .gap(8.0)
                .flex_wrap()
                .items_end()
                .child(custom_field.grow(1.0).min_w(k.text_size(180.0).min(240.0)).w(0.0))
                .child(widgets::beside_field(k, "Pause", |s: &mut App| s.submit_custom_pause()).key("dnd-custom-submit"))
                .child(widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| s.toggle_custom_pause(tx)).key("dnd-custom-cancel")),
        );
        if let Some(error) = &app.notifications.custom_pause_error {
            form = form.child(widgets::problem(k, error).key("dnd-custom-error"));
        }
        content = content.child(form);
    }

    settings::setting_block(k, "Do not disturb", "Pause desktop notifications and sounds right now.", content)
}

/// Draws the daily Do Not Disturb schedule switch, weekday toggles, and start/end time inputs.
fn dnd_schedule_section(app: &App, k: &Kit, enabled: bool, member_tz: Option<&str>) -> El {
    let toggle = Switch::new(enabled)
        .key("dnd-schedule-toggle")
        .label("Pause on a daily schedule")
        .hide_label()
        .on_toggle(move |s: &mut App| s.toggle_dnd_schedule(!enabled))
        .build(k);

    let mut block = col().w_full().gap(12.0).child(settings::setting_row(
        k,
        "Daily schedule",
        "Pause notifications automatically during the same hours on chosen days.",
        toggle,
    ));

    if enabled {
        let mut days_row = row().key("dnd-schedule-days").w_full().gap(6.0).flex_wrap();
        for day in ALL_WEEKDAYS {
            let active = app.notifications.schedule_days.contains(&day);
            let slug = weekday_short(day).to_ascii_lowercase();
            let mut chip = row()
                .key(format!("dnd-day-{slug}"))
                .min_h(k.text_size(30.0))
                .min_w(k.text_size(44.0))
                .px(8.0)
                .center()
                .radius(k.radius.md)
                .fill(if active { theme::tokens(k).mention } else { k.c.layer_02 })
                .border(1.0, if active { k.c.text_accent } else { k.c.border_weak })
                .hover_fill(k.c.hover)
                .focusable(true)
                .press_on_return()
                .role("checkbox")
                .checked(active)
                .label(weekday_full(day))
                .on_press(move |s: &mut App| s.toggle_dnd_schedule_day(day))
                .child(text(weekday_short(day)).font(k.text(TextStyle::new(12.5, if active { 600.0 } else { 500.0 }))).color(if active {
                    k.c.text_accent
                } else {
                    k.c.text_muted
                }));
            if active {
                chip = chip.focus_selected(true);
            }
            days_row = days_row.child(chip);
        }

        let time_width = k.text_size(116.0).min(156.0);
        let start_field = col()
            .key("dnd-schedule-start-wrap")
            .w(time_width)
            .gap(4.0)
            .child(text("From").font(k.ty.text_small_medium).color(k.c.text_muted))
            .child(
                TextInput::new(&app.notifications.schedule_start)
                    .label("Schedule start time")
                    .placeholder("22:00")
                    .width(None)
                    .on_edit(App::dnd_schedule_start)
                    .on_submit(|s: &mut App, _| s.save_dnd_schedule())
                    .build(k)
                    .key("dnd-schedule-start")
                    .on_key_preview(escape_closes_top),
            );
        let end_field = col()
            .key("dnd-schedule-end-wrap")
            .w(time_width)
            .gap(4.0)
            .child(text("To").font(k.ty.text_small_medium).color(k.c.text_muted))
            .child(
                TextInput::new(&app.notifications.schedule_end)
                    .label("Schedule end time")
                    .placeholder("08:00")
                    .width(None)
                    .on_edit(App::dnd_schedule_end)
                    .on_submit(|s: &mut App, _| s.save_dnd_schedule())
                    .build(k)
                    .key("dnd-schedule-end")
                    .on_key_preview(escape_closes_top),
            );

        let tz_note = match member_tz.or_else(|| app.zone.iana_name()) {
            Some(tz) => format!("Uses {tz}. Overnight ranges (such as 22:00 to 08:00) end the next morning."),
            None => "Overnight ranges (such as 22:00 to 08:00) end the next morning.".to_owned(),
        };

        let mut panel = col()
            .key("dnd-schedule-panel")
            .w_full()
            .padding(14.0)
            .gap(12.0)
            .radius(k.radius.lg)
            .fill(k.c.bg_base)
            .border(1.0, k.c.border_weak)
            .child(days_row)
            .child(
                row()
                    .w_full()
                    .gap(10.0)
                    .flex_wrap()
                    .items_end()
                    .child(start_field)
                    .child(end_field)
                    .child(widgets::beside_field(k, "Save schedule", |s: &mut App| s.save_dnd_schedule()).key("dnd-schedule-save")),
            )
            .child(text(tz_note).font(k.ty.text_small).color(k.c.text_muted).wrap());

        if let Some(error) = &app.notifications.schedule_error {
            panel = panel.child(widgets::problem(k, error).key("dnd-schedule-error"));
        }
        block = block.child(panel);
    }

    block
}

/// Closes the active inline form or Preferences dialog on the first unmodified Escape even when a
/// text input holds focus.
fn escape_closes_top(app: &mut App, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if event.key == Key::Escape && event.mods == Mods::NONE {
        return app.close_top(tx);
    }
    false
}
