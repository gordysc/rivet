//! The custom emoji management dialog: searchable list, upload/drop/paste form, alias form,
//! inline rename, and permission-aware actions.

use rivet_core::emoji::{CustomEmoji, MAX_CUSTOM_EMOJI};
use rune::{El, GrowthSpec, Key, ScrollSpec, SurfaceFit, Tx, col, el, icon, row, text};
use rune_kit::{Dialog, Kit, ScrollBar, TextInput};

use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::emoji_manager::{
    AddAliasForm, AddImageForm, EmojiManager, InlineRename, ManagerMode, can_add, can_edit, validate_alias, validate_new_name,
};
use crate::ui::{Ui, dialogs, emoji, settings, time, widgets};
use crate::{icons, theme};

/// Width of the Custom emoji management dialog at standard window sizes.
const DIALOG_WIDTH: f32 = 760.0;
/// Estimated height of one custom emoji row in the virtualized list.
const EMOJI_ROW_HEIGHT: f32 = 54.0;

/// Mounts the Custom emoji management dialog into `ui.layer` when [`EmojiManager::open`] is set.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    let Some(home) = &app.home else { return };
    if !home.emoji_manager.is_open() {
        return;
    }
    let k = ui.k;
    let width = (ui.width - 32.0).min(DIALOG_WIDTH);
    let height = (ui.height - 48.0).clamp(380.0, 580.0);

    let (title, body) = match &home.emoji_manager.mode {
        ManagerMode::List => ("Custom emoji", list_view(app, home, k)),
        ManagerMode::AddImage(form) => ("Add custom emoji", add_image_view(home, form, k)),
        ManagerMode::AddAlias(form) => ("Add emoji alias", add_alias_view(home, form, k)),
    };

    Dialog::new("emoji-manager", title)
        .width(width)
        .height(height)
        .open(true)
        .focus_return("workspace")
        .on_close(|s: &mut App| s.close_emoji_manager())
        .child(body.on_key_preview(handle_manager_escape))
        .build(k, &mut ui.layer);
}

/// Closes the active emoji manager layer (inline rename, add form, or dialog) on one Escape even
/// when a text field inside the dialog has keyboard focus.
fn handle_manager_escape(app: &mut App, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if event.key == Key::Escape && event.mods.is_empty() {
        return app.close_top(tx);
    }
    false
}

/// Draws the main searchable custom emoji list, permission-aware header controls, and empty states.
fn list_view(app: &App, home: &Home, k: &Kit) -> El {
    let manager = &home.emoji_manager;
    let total = home.store.custom_emojis().len();
    let allowed_add = can_add(&home.store);
    let filtered = manager.filtered(&home.store);

    let search = TextInput::new(&manager.query)
        .label("Search custom emoji")
        .placeholder("Search by name, alias, or creator…")
        .width(None)
        .on_edit(App::emoji_manager_search_mut)
        .on_change(|s: &mut App, _| s.emoji_manager_search_changed())
        .build(k)
        .key("emoji-manager-search");

    let mut header_actions = row().gap(8.0).flex_wrap().center_y();
    if allowed_add {
        header_actions = header_actions
            .child(
                widgets::secondary(k, "Add alias", |s: &mut App, tx: &mut Tx| s.emoji_manager_start_add_alias(None, tx))
                    .key("emoji-add-alias-btn"),
            )
            .child(
                widgets::primary(k, "Add emoji", |s: &mut App, tx: &mut Tx| s.emoji_manager_start_add_image(tx)).key("emoji-add-image-btn"),
            );
    }

    let count_label = match total {
        0 => "No custom emoji".to_owned(),
        1 => "1 custom emoji".to_owned(),
        n => format!("{n} custom emoji"),
    };

    let toolbar = col()
        .w_full()
        .px(20.0)
        .pb(12.0)
        .gap(8.0)
        .child(row().w_full().gap(10.0).flex_wrap().center_y().child(search.grow(1.0).min_w(k.text_size(200.0))).child(header_actions))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .justify_between()
                .child(text(count_label).font(k.ty.text_small).color(k.c.text_muted))
                .children(
                    (!allowed_add)
                        .then(|| text(add_policy_note(home)).font(k.ty.text_small).color(k.c.text_muted).truncate().shrink().min_w(0.0)),
                ),
        );

    let body = if total == 0 {
        let detail = if allowed_add {
            "Add your team's pictures or aliases so everyone can use them in messages and reactions."
        } else {
            add_policy_note(home)
        };
        let action = allowed_add.then(|| {
            widgets::primary(k, "Add emoji", |s: &mut App, tx: &mut Tx| s.emoji_manager_start_add_image(tx)).key("emoji-empty-add")
        });
        widgets::empty(k, &icons::SMILE, "No custom emoji yet", detail, action)
    } else if filtered.is_empty() {
        let clear = widgets::secondary(k, "Clear search", |s: &mut App| {
            if let Some(home) = &mut s.home {
                home.emoji_manager.query = rune::TextEdit::default();
            }
            s.emoji_manager_search_changed();
        })
        .key("emoji-clear-search");
        widgets::empty(k, &icons::SEARCH, "No matching emoji", "Try another name or clear the search filter.", Some(clear))
    } else {
        let row_count = filtered.len();
        let ids: Vec<rivet_core::EmojiId> = filtered.iter().map(|entry| entry.id).collect();
        let ids_for_key = ids.clone();
        let kit = k.clone();
        let renaming_key = manager.renaming.as_ref().map(|r| (r.id, r.edit.text.clone(), r.error.clone()));
        let version = (
            home.store.emoji_version(),
            home.emoji_images.version(),
            manager.query.text.clone(),
            renaming_key,
            k.dark,
            theme::tokens(k).reduced_motion,
            app.preferences.text_size,
        );
        let row_height = k.text_size(EMOJI_ROW_HEIGHT);
        let rows = col()
            .key("emoji-manager-rows")
            .role("list")
            .label("Custom emoji")
            .w_full()
            .px(12.0)
            .pt(6.0)
            .pb(12.0)
            .growth(GrowthSpec::default())
            .virtual_rows(
                row_count,
                row_height,
                move |_: &App, i| ids_for_key.get(i).map_or_else(|| format!("emoji-row-{i}"), |id| format!("emoji-row-{id}")).into(),
                move |s: &App, i| render_list_row(s, &kit, ids.get(i).copied()),
            )
            .virtual_rows_version(version);
        let scroller = col()
            .key("emoji-manager-scroll")
            .w_full()
            .h_full()
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: false })
            .on_scroll_offset_state(move |s: &mut App, pos, tx| s.emoji_manager_scrolled(pos, row_height, tx))
            .child(rows);
        ScrollBar::scroll_bar(scroller, k)
    };

    col()
        .key("emoji-manager-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(toolbar)
        .child(settings::divider(k))
        .child(el().w_full().grow(1.0).min_h(0.0).child(body))
}

/// Renders one custom emoji row in the management list (normal display or inline rename).
fn render_list_row(app: &App, k: &Kit, id: Option<rivet_core::EmojiId>) -> El {
    let Some(home) = &app.home else { return el() };
    let Some(id) = id else { return el() };
    let Some(entry) = home.store.custom_emoji_by_id(id) else { return el() };

    if let Some(renaming) = home.emoji_manager.renaming.as_ref().filter(|r| r.id == id) {
        return inline_rename_row(home, entry, renaming, k);
    }

    let box_size = k.text_size(34.0).min(44.0);
    let preview = row()
        .size(box_size, box_size)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .center()
        .child(emoji::boxed(k, home, &entry.name, 20.0, box_size - 4.0));

    let creator = EmojiManager::creator_name(&home.store, entry.created_by);
    let raw_when = time::ago(entry.created_at, app.now, &app.zone);
    // `time::ago` prefixes calendar dates with "on " for sentences; drop it after a middot.
    let when = raw_when.strip_prefix("on ").unwrap_or(&raw_when);
    let mut meta_parts = vec![format!("Added by {creator} · {when}")];
    if let Some(target) = entry.alias_target() {
        meta_parts.insert(0, format!("Alias for :{target}:"));
    } else if let Some(img) = entry.image()
        && img.animated
    {
        meta_parts.push("Animated GIF".into());
    }
    let meta = meta_parts.join(" · ");

    let mut actions = row().gap(4.0).center_y();
    if can_add(&home.store) {
        let target_name = entry.name.clone();
        actions = actions.child(
            widgets::icon_button(k, &icons::TAG, "Add alias", move |s: &mut App, tx: &mut Tx| {
                s.emoji_manager_start_add_alias(Some(target_name.clone()), tx);
            })
            .label(format!("Add alias for {}", entry.name))
            .key(format!("emoji-alias-{id}")),
        );
    }
    if can_edit(&home.store, entry) {
        actions = actions
            .child(
                widgets::icon_button(k, &icons::PENCIL, "Rename", move |s: &mut App, tx: &mut Tx| {
                    s.emoji_manager_start_rename(id, tx);
                })
                .label(format!("Rename {}", entry.name))
                .key(format!("emoji-rename-{id}")),
            )
            .child(
                widgets::icon_button(k, &icons::TRASH, "Remove", move |s: &mut App| {
                    s.ask_to_remove_emoji(id);
                })
                .label(format!("Remove {}", entry.name))
                .key(format!("emoji-remove-{id}")),
            );
    }

    row()
        .role("listitem")
        .label(format!(":{}:, {meta}", entry.name))
        .w_full()
        .min_h(k.text_size(EMOJI_ROW_HEIGHT))
        .px(10.0)
        .py(8.0)
        .gap(12.0)
        .center_y()
        .radius(k.radius.md)
        .hover_fill(k.c.layer_01)
        .child(preview)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(format!(":{}:", entry.name)).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .child(text(meta).font(k.ty.text_small).color(k.c.text_muted).truncate()),
        )
        .child(actions)
}

/// Renders an inline rename editor inside a list row.
fn inline_rename_row(home: &Home, entry: &CustomEmoji, renaming: &InlineRename, k: &Kit) -> El {
    let id = entry.id;
    let box_size = k.text_size(34.0).min(44.0);
    let preview = row()
        .size(box_size, box_size)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .center()
        .child(emoji::boxed(k, home, &entry.name, 20.0, box_size - 4.0));

    let live_err = if renaming.edit.text.trim().is_empty() {
        renaming.error.clone()
    } else {
        renaming.error.clone().or_else(|| validate_new_name(&home.store, &renaming.edit.text, Some(id)).err())
    };

    let field = TextInput::new(&renaming.edit)
        .label("New emoji name")
        .placeholder("emoji_name")
        .width(None)
        .invalid(live_err.is_some())
        .on_edit(App::emoji_manager_rename_mut)
        .on_change(|s: &mut App, _| s.emoji_manager_rename_changed())
        .on_submit(|s: &mut App, _| s.emoji_manager_commit_rename())
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Escape {
                return s.close_top(tx);
            }
            false
        })
        .build(k)
        .key(format!("emoji-rename-input-{id}"));

    let mut content = col().grow(1.0).min_w(0.0).gap(6.0).child(
        row()
            .w_full()
            .gap(8.0)
            .flex_wrap()
            .center_y()
            .child(field.grow(1.0).min_w(k.text_size(160.0)))
            .child(widgets::quiet(k, "Cancel", |s: &mut App| s.emoji_manager_cancel_rename()).key("emoji-rename-cancel"))
            .child(widgets::primary(k, "Save", |s: &mut App| s.emoji_manager_commit_rename()).key("emoji-rename-save")),
    );
    if let Some(reason) = live_err {
        content = content.child(widgets::problem(k, &reason));
    }

    row()
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(12.0)
        .items_start()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_focus)
        .child(preview)
        .child(content)
}

/// Draws the "Add custom emoji" upload/drop/paste form with pre-send rules and live validation.
fn add_image_view(home: &Home, form: &AddImageForm, k: &Kit) -> El {
    let preview_side = k.text_size(64.0).min(80.0);
    let drop_border = if form.drop_hover { k.c.border_focus } else { k.c.border_base };
    let drop_fill = if form.drop_hover { k.c.text_accent.alpha(0.08) } else { k.c.layer_01 };

    let image_picker = match &form.staged {
        Some(staged) => {
            let thumb = match &staged.preview {
                Some(pixels) => el()
                    .size(preview_side, preview_side)
                    .radius(k.radius.md)
                    .pixels_fit(pixels, SurfaceFit::Fit)
                    .border(1.0, k.c.border_weak)
                    .a11y_hidden(),
                None => row()
                    .size(preview_side, preview_side)
                    .radius(k.radius.md)
                    .fill(k.c.layer_02)
                    .center()
                    .a11y_hidden()
                    .child(icon(&icons::IMAGE, k.text_size(24.0)).color(k.c.icon_muted)),
            };
            row()
                .key("emoji-staged-preview")
                .w_full()
                .padding(14.0)
                .gap(14.0)
                .center_y()
                .radius(k.radius.lg)
                .fill(drop_fill)
                .border(1.5, drop_border)
                .on_drop_files(|s: &mut App, paths, _| s.emoji_manager_drop_files(paths))
                .on_drop_hover(|s: &mut App, over, _| s.emoji_manager_set_drop_hover(over))
                .child(thumb)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(3.0)
                        .child(text(staged.file_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                        .child(text(format_bytes(staged.size)).font(k.ty.text_small).color(k.c.text_muted)),
                )
                .child(
                    widgets::secondary(k, "Change image", |s: &mut App, tx: &mut Tx| s.emoji_manager_choose_file(tx))
                        .key("emoji-choose-image"),
                )
        }
        None => col()
            .key("emoji-drop-zone")
            .w_full()
            .padding(20.0)
            .gap(8.0)
            .items_center()
            .radius(k.radius.lg)
            .fill(drop_fill)
            .border(1.5, drop_border)
            .on_drop_files(|s: &mut App, paths, _| s.emoji_manager_drop_files(paths))
            .on_drop_hover(|s: &mut App, over, _| s.emoji_manager_set_drop_hover(over))
            .child(
                row()
                    .size(k.text_size(40.0), k.text_size(40.0))
                    .radius(k.radius.md)
                    .fill(k.c.layer_02)
                    .center()
                    .a11y_hidden()
                    .child(icon(&icons::UPLOAD, k.text_size(20.0)).color(k.c.icon_muted)),
            )
            .child(
                text(if form.drop_hover { "Drop image to use as emoji" } else { "Drop, paste, or choose an image" })
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .wrap()
                    .align(rune::Align::Center),
            )
            .child(
                text("PNG, GIF, JPEG, or WebP under 10 MB. Resized to at most 128 × 128 px (256 KB).")
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .wrap()
                    .align(rune::Align::Center),
            )
            .child(row().pt(4.0).child(if form.checking {
                widgets::busy(k, "Reading image…")
            } else {
                widgets::secondary(k, "Choose image", |s: &mut App, tx: &mut Tx| s.emoji_manager_choose_file(tx)).key("emoji-choose-image")
            })),
    };

    let live_name_err = if form.name.text.trim().is_empty() { None } else { validate_new_name(&home.store, &form.name.text, None).err() };
    let shown_error = form.error.as_deref().or(live_name_err.as_deref());

    let name_field = TextInput::new(&form.name)
        .label("Emoji name")
        .placeholder("party_parrot")
        .width(None)
        .invalid(shown_error.is_some())
        .on_edit(App::emoji_add_name_mut)
        .on_change(|s: &mut App, _| s.emoji_add_name_changed())
        .on_submit(|s: &mut App, _| s.emoji_manager_submit_image())
        .build(k)
        .key("emoji-add-name");

    let mut form_body = col()
        .w_full()
        .padding(20.0)
        .gap(16.0)
        .child(image_picker)
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(text("Name").font(k.ty.text_small_medium).color(k.c.text_base))
                .child(name_field)
                .child(
                    text(format!(
                        "Use lowercase letters, digits, _, -, + or ', up to 100 characters. No colons, skin tones, or built-in names. Limit: {MAX_CUSTOM_EMOJI} per workspace."
                    ))
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .wrap(),
                ),
        );
    if let Some(reason) = shown_error {
        form_body = form_body.child(widgets::problem(k, reason));
    }

    let submit = match form.busy_label {
        Some(label) => widgets::busy(k, label).key("emoji-add-busy"),
        None => widgets::primary(k, "Add emoji", |s: &mut App| s.emoji_manager_submit_image()).key("emoji-add-submit"),
    };

    col()
        .key("emoji-manager-add")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .on_paste_content(|s: &mut App, clipboard, _| {
            let _ = s.emoji_manager_paste(clipboard);
        })
        .child(el().w_full().grow(1.0).min_h(0.0).child(widgets::scroll(k, "emoji-add-scroll", form_body)))
        .child(settings::divider(k))
        .child(dialogs::footer(widgets::quiet(k, "Back", |s: &mut App| s.emoji_manager_back_to_list()).key("emoji-add-back"), submit))
}

/// Draws the "Add emoji alias" form with live target preview and pre-send validation.
fn add_alias_view(home: &Home, form: &AddAliasForm, k: &Kit) -> El {
    let target_clean = form.target.text.trim().trim_matches(':');
    let target_preview = (!target_clean.is_empty()).then(|| {
        let side = k.text_size(30.0).min(38.0);
        row()
            .key("emoji-alias-target-preview")
            .px(10.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(emoji::boxed(k, home, target_clean, 18.0, side))
            .child(text(format!(":{target_clean}:")).font(k.ty.text_small_medium).color(k.c.text_base))
    });

    let live_err = if form.name.text.trim().is_empty() || target_clean.is_empty() {
        None
    } else {
        validate_alias(&home.store, &form.name.text, target_clean).err()
    };
    let shown_error = form.error.as_deref().or(live_err.as_deref());

    let target_field = TextInput::new(&form.target)
        .label("Target emoji")
        .placeholder("tada or party_parrot")
        .width(None)
        .on_edit(App::emoji_alias_target_mut)
        .on_change(|s: &mut App, _| s.emoji_alias_changed())
        .on_submit(|s: &mut App, _| s.emoji_manager_submit_alias())
        .build(k)
        .key("emoji-alias-target");

    let name_field = TextInput::new(&form.name)
        .label("New alias name")
        .placeholder("celebrate")
        .width(None)
        .invalid(shown_error.is_some())
        .on_edit(App::emoji_alias_name_mut)
        .on_change(|s: &mut App, _| s.emoji_alias_changed())
        .on_submit(|s: &mut App, _| s.emoji_manager_submit_alias())
        .build(k)
        .key("emoji-alias-name");

    let mut form_body = col()
        .w_full()
        .padding(20.0)
        .gap(16.0)
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(text("Emoji to alias").font(k.ty.text_small_medium).color(k.c.text_base))
                .child(target_field)
                .children(target_preview),
        )
        .child(
            col().w_full().gap(6.0).child(text("Alias name").font(k.ty.text_small_medium).color(k.c.text_base)).child(name_field).child(
                text("Use lowercase letters, digits, _, -, + or ', up to 100 characters. No colons, skin tones, or built-in names.")
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .wrap(),
            ),
        );
    if let Some(reason) = shown_error {
        form_body = form_body.child(widgets::problem(k, reason));
    }

    let submit = if form.busy {
        widgets::busy(k, "Adding alias…").key("emoji-alias-busy")
    } else {
        widgets::primary(k, "Add alias", |s: &mut App| s.emoji_manager_submit_alias()).key("emoji-alias-submit")
    };

    col()
        .key("emoji-manager-alias")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(el().w_full().grow(1.0).min_h(0.0).child(widgets::scroll(k, "emoji-alias-scroll", form_body)))
        .child(settings::divider(k))
        .child(dialogs::footer(widgets::quiet(k, "Back", |s: &mut App| s.emoji_manager_back_to_list()).key("emoji-alias-back"), submit))
}

/// Plain explanation of why the current member cannot add custom emoji.
fn add_policy_note(home: &Home) -> &'static str {
    use rivet_core::workspace::{Role, WhoCan};
    if home.store.me().role == Role::Guest {
        return "Guests can view custom emoji, but can't add or change them.";
    }
    match home.store.workspace().settings.add_emoji {
        WhoCan::Owners => "Only workspace owners can add custom emoji.",
        WhoCan::Admins => "Only workspace admins can add custom emoji.",
        WhoCan::Members => "You can view custom emoji in this workspace.",
    }
}
