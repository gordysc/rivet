//! Full-window file viewer overlay: zoomable and pannable full-resolution images, syntax-highlighted
//! full text and code files (up to [`MAX_VIEWER_TEXT_BYTES`]), and media/document inspection cards,
//! with Previous/Next stepping, download with progress and cancel, "Show in channel", and full
//! keyboard navigation.

use rivet_core::file::FileKind;
use rune::{El, Key, KeyEvent, Mods, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, ImageZoom, Kit, Preview, ScrollBar, Spinner};

use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::files::{
    FileImageState, FileTextState, FileViewer, MAX_VIEWER_TEXT_BYTES, ViewerItem, can_open_externally, file_type_label, format_duration,
    syntax_language,
};
use crate::ui::files::{download_progress_bar, highlighted_code_block, icon_for_file};
use crate::ui::{Ui, time, widgets};
use crate::{icons, theme};

/// Element key for the modal file viewer root.
pub const VIEWER_KEY: &str = "file-viewer";
/// Element key for the embedded zoomable image stage inside the viewer.
pub const IMAGE_PANE_KEY: &str = "viewer-image-pane";
/// Keyboard pan step in points when moving a zoomed image with arrow keys.
const KEY_PAN_STEP: f32 = 48.0;

/// Mounts the full-window file viewer onto `ui.layer` when open.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    let Some(home) = &app.home else { return };
    let Some(viewer) = &home.files.viewer else { return };
    let k = ui.k;
    let item = viewer.current();
    let file = &item.file;

    let top = top_bar(app, home, viewer, item, k);
    let body = stage(app, home, viewer, item, ui);
    let bottom = bottom_bar(home, viewer, item, k);

    let mut shell =
        col().w_full().h_full().min_w(0.0).min_h(0.0).child(top).child(el().w_full().grow(1.0).min_w(0.0).min_h(0.0).child(body));
    if let Some(bar) = bottom {
        shell = shell.child(bar);
    }

    let mut root = el()
        .key(VIEWER_KEY)
        .role("dialog")
        .label(format!("File viewer: {}", file.name))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(k.c.black.alpha(0.84))
        .focusable(true)
        .no_focus_ring()
        .modal_tx(true, |s: &mut App, tx: &mut Tx| s.close_file_viewer(tx))
        .on_key_preview(handle_viewer_key)
        .child(shell);

    if let Some(return_key) = &viewer.return_focus {
        root = root.focus_return(return_key.clone());
    }
    ui.layer.push(root);
}

/// Top bar showing file name, uploader, timestamp, counter, and actions ("Show in channel", Copy,
/// Open, Download, Close).
fn top_bar(app: &App, home: &Home, viewer: &FileViewer, item: &ViewerItem, k: &Kit) -> El {
    let file = &item.file;
    let id = file.id;
    let author = home.member_name(file.uploaded_by);
    let when = format!("{}, {}", time::date_long(file.created_at, &app.zone), time::clock(file.created_at, &app.zone));
    let sub = if viewer.items.len() > 1 {
        format!("{author} · {when} · {} of {}", viewer.index + 1, viewer.items.len())
    } else {
        format!("{author} · {when}")
    };
    let active_dl = home.files.active_download(id);
    let can_open = can_open_externally(file);

    let left = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(10.0)
        .center_y()
        .child(
            row()
                .size(k.text_size(32.0).min(42.0), k.text_size(32.0).min(42.0))
                .radius(k.radius.md)
                .center()
                .fill(k.c.layer_02)
                .a11y_hidden()
                .child(icon(icon_for_file(file), k.text_size(16.0)).color(k.c.icon_base)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(text(file.name.clone()).key("viewer-file-name").font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .child(text(sub).key("viewer-file-meta").font(k.ty.small).color(k.c.text_muted).truncate()),
        );

    let mut actions = row().gap(6.0).center_y();
    if let Some(origin) = item.origin {
        actions = actions.child(
            Button::new("Show in channel")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App, tx: &mut Tx| s.show_file_in_channel(origin, tx))
                .build(k)
                .key("viewer-show-in-channel"),
        );
    }
    if file.kind == FileKind::Text
        && let Some(FileTextState::Ready(content)) = home.files.texts.state(id)
    {
        let copy_str = content.text.clone();
        actions = actions.child(
            Button::new("Copy")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    tx.copy(&copy_str);
                    s.toast("Copied.");
                })
                .build(k)
                .key("viewer-copy"),
        );
    }
    if active_dl.is_none() {
        let origin = item.origin;
        if can_open {
            let open_file = file.clone();
            actions = actions.child(
                Button::new("Open")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| s.download_workspace_file_from(open_file.clone(), origin, true))
                    .build(k)
                    .key("viewer-open"),
            );
        }
        let dl_file = file.clone();
        actions = actions.child(
            Button::new("Download")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.download_workspace_file_from(dl_file.clone(), origin, false))
                .build(k)
                .key("viewer-download"),
        );
    }
    actions = actions.child(
        IconButton::new(&icons::CLOSE)
            .variant(IconButtonVariant::Ghost)
            .control_size(ControlSize::Regular)
            .label("Close viewer")
            .help("Close (Escape)")
            .on_press(|s: &mut App, tx: &mut Tx| s.close_file_viewer(tx))
            .build(k)
            .key("viewer-close")
            .autofocus(),
    );

    let mut header = col()
        .w_full()
        .fill(theme::tokens(k).raised)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(row().w_full().min_w(0.0).px(16.0).py(10.0).gap(12.0).center_y().child(left).child(actions));

    if let Some(dl) = active_dl {
        header = header.child(download_progress_bar(k, dl, file.name.as_str(), "viewer"));
    }
    header
}

/// Center stage holding the active file preview flanked by Previous / Next navigation buttons.
fn stage(app: &App, home: &Home, viewer: &FileViewer, item: &ViewerItem, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let content = match item.file.kind {
        FileKind::Image => image_stage(app, home, viewer, item, ui),
        FileKind::Text => text_stage(home, item, k),
        FileKind::Video | FileKind::Audio | FileKind::Pdf | FileKind::Other => media_or_file_stage(home, item, k),
    };

    let mut container = el().w_full().h_full().min_w(0.0).min_h(0.0).child(content);
    if viewer.items.len() > 1 {
        let prev = nav_arrow(k, &icons::ARROW_LEFT, "Previous file", viewer.can_prev(), -1, "viewer-prev");
        let next = nav_arrow(k, &icons::ARROW_RIGHT, "Next file", viewer.can_next(), 1, "viewer-next");
        container = container
            .child(el().pin(Some(14.0), Some(0.0), None, Some(0.0)).center_y().child(prev))
            .child(el().pin(None, Some(0.0), Some(14.0), Some(0.0)).center_y().child(next));
    }
    container
}

/// Draws a floating Previous or Next circular navigation button on the left/right edge of the stage.
fn nav_arrow(k: &Kit, glyph: &'static rune::Icon, label: &'static str, enabled: bool, delta: isize, key: &'static str) -> El {
    let side = k.text_size(38.0).min(48.0);
    let mut btn = row()
        .key(key)
        .size(side, side)
        .radius(side * 0.5)
        .center()
        .fill(theme::tokens(k).raised)
        .border(1.0, k.c.border_weak)
        .shadow(2.0, 12.0, k.c.black.alpha(0.24))
        .role("button")
        .label(label)
        .help(label)
        .child(icon(glyph, k.text_size(18.0)).color(if enabled { k.c.icon_base } else { k.c.icon_muted }).a11y_hidden());
    if enabled {
        btn = btn.hover_fill(k.c.hover).focusable(true).press_on_return().on_press(move |s: &mut App| s.step_file_viewer(delta));
    } else {
        btn = btn.disabled(true).opacity(0.42);
    }
    btn
}

/// Draws the zoomable, pannable full-resolution image stage using [`rune_kit::ImageZoom`] and
/// [`Preview::pane`].
fn image_stage(app: &App, home: &Home, viewer: &FileViewer, item: &ViewerItem, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let file = &item.file;
    let id = file.id;
    let reduced = app.preferences.reduced_motion.unwrap_or(false);
    let full_state = home.files.full_images.state(id);
    let thumb_px = home.files.thumbs.pixels(id);

    match full_state {
        Some(FileImageState::Ready(pixels)) => zoomable_image(pixels, file.name.clone(), &viewer.zoom, k, ui, reduced, false),
        Some(FileImageState::Failed) => {
            let retry = widgets::secondary(k, "Try again", move |s: &mut App| s.retry_viewer_image(id)).key("viewer-retry-image");
            let dl_file = file.clone();
            let origin = item.origin;
            let dl = widgets::quiet(k, "Download", move |s: &mut App| s.download_workspace_file_from(dl_file.clone(), origin, false))
                .key("viewer-failed-download");
            col().w_full().h_full().center().child(
                col()
                    .px(24.0)
                    .py(20.0)
                    .gap(10.0)
                    .items_center()
                    .radius(k.radius.lg)
                    .fill(theme::tokens(k).raised)
                    .border(1.0, k.c.border_weak)
                    .child(icon(&icons::IMAGE, k.text_size(28.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(text("Couldn't load the full image").font(k.ty.ui_medium).color(k.c.text_base))
                    .child(text("Try again, or download a copy to open it on your computer.").font(k.ty.text_small).color(k.c.text_muted))
                    .child(row().gap(8.0).child(retry).child(dl)),
            )
        }
        Some(FileImageState::Loading) | None => {
            if let Some(thumb) = thumb_px {
                zoomable_image(thumb, file.name.clone(), &viewer.zoom, k, ui, reduced, true)
            } else {
                col().w_full().h_full().center().child(
                    row()
                        .px(16.0)
                        .py(10.0)
                        .gap(8.0)
                        .center_y()
                        .radius(k.radius.md)
                        .fill(theme::tokens(k).raised)
                        .border(1.0, k.c.border_weak)
                        .child(Spinner::new().size(k.text_size(16.0)).color(k.c.icon_muted).build(k))
                        .child(text("Loading image…").font(k.ty.ui).color(k.c.text_base)),
                )
            }
        }
    }
}

/// Wraps `pixels` in [`Preview::pane`] with wheel zoom, drag pan, pinch magnify, and optional
/// loading indicator while upgrading from thumbnail to full resolution.
fn zoomable_image(pixels: &rune::Pixels, name: String, zoom: &ImageZoom, k: &Kit, ui: &Ui<'_>, reduced: bool, upgrading: bool) -> El {
    let (pw, ph) = pixels.size();
    let natural = [pw.max(1) as f32, ph.max(1) as f32];
    let stage_size = [ui.width.max(240.0), (ui.height - 110.0).max(200.0)];
    let img_el = el().key("viewer-image-surface").pixels_fit(pixels, SurfaceFit::Fit);

    let pane = Preview::pane(
        |s: &mut App| s.home.as_mut().and_then(|home| home.files.viewer.as_mut()).map_or(&mut s.stray_zoom, |viewer| &mut viewer.zoom),
        natural,
        img_el,
    )
    .key(IMAGE_PANE_KEY)
    .inset([18.0, 72.0, 18.0, 72.0])
    .radius(k.radius.sm)
    .label(format!("Image {name}"))
    .build(zoom, k, stage_size, reduced)
    .on_wheel(|s: &mut App, ev, tx| {
        if let Some(viewer) = s.home.as_mut().and_then(|home| home.files.viewer.as_mut()) {
            // Plain vertical wheel zooms smoothly about the pointer; Ctrl/Cmd + wheel also zooms.
            if !ev.mods.ctrl && !ev.mods.cmd && ev.dy.is_finite() && ev.dy.abs() > 0.0 {
                let factor = if ev.dy < 0.0 { 1.15 } else { 1.0 / 1.15 };
                let next = viewer.zoom.scale() * factor;
                viewer.zoom.zoom_at(next, [ev.x, ev.y], tx);
                return true;
            }
            return viewer.zoom.wheel(ev, tx);
        }
        false
    });

    if !upgrading {
        return pane;
    }
    el().w_full().h_full().child(pane).child(
        row().pin(Some(0.0), Some(14.0), Some(0.0), None).justify_center().child(
            row()
                .key("viewer-loading-full")
                .px(12.0)
                .py(6.0)
                .gap(8.0)
                .center_y()
                .radius(k.radius.md)
                .fill(theme::tokens(k).raised)
                .border(1.0, k.c.border_weak)
                .child(Spinner::new().size(k.text_size(13.0)).color(k.c.icon_muted).build(k))
                .child(text("Loading full resolution…").font(k.ty.small).color(k.c.text_muted)),
        ),
    )
}

/// Draws the full scrollable syntax-highlighted text/code viewer up to [`MAX_VIEWER_TEXT_BYTES`].
fn text_stage(home: &Home, item: &ViewerItem, k: &Kit) -> El {
    let file = &item.file;
    let id = file.id;
    let file_size = file.size;
    let lang = syntax_language(file);
    let upgrading = home.files.texts.is_loading_limit(id, MAX_VIEWER_TEXT_BYTES);

    let body = match home.files.texts.state(id) {
        Some(FileTextState::Ready(content)) => {
            let line_count = content.text.lines().count().max(1);
            let mut panel = col()
                .w_full()
                .h_full()
                .min_w(0.0)
                .min_h(0.0)
                .radius(k.radius.lg)
                .fill(theme::tokens(k).raised)
                .border(1.0, k.c.border_weak);

            let mut info_bar = row()
                .w_full()
                .px(16.0)
                .py(8.0)
                .gap(10.0)
                .center_y()
                .justify_between()
                .fill(k.c.layer_02)
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
                .child(
                    text(format!(
                        "{} · {} lines · {}",
                        file_type_label(file),
                        line_count,
                        format_bytes(u64::try_from(file.size).unwrap_or(0))
                    ))
                    .font(k.ty.small)
                    .color(k.c.text_muted),
                );
            if upgrading {
                info_bar = info_bar.child(widgets::busy(k, "Loading full file…"));
            } else if content.truncated {
                info_bar = info_bar.child(
                    text(format!("Showing first {}. Download to read the rest.", format_bytes(MAX_VIEWER_TEXT_BYTES as u64)))
                        .key("viewer-text-truncated")
                        .font(k.ty.small)
                        .color(k.c.text_accent),
                );
            }
            panel = panel.child(info_bar);

            let scrolled = ScrollBar::scroll_bar(
                col()
                    .key("viewer-text-scroll")
                    .w_full()
                    .h_full()
                    .min_h(0.0)
                    .padding(16.0)
                    .scroll(ScrollSpec { stick_bottom: false })
                    .child(highlighted_code_block(k, &content.text, lang, None)),
                k,
            );
            panel.child(el().w_full().grow(1.0).min_h(0.0).child(scrolled))
        }
        Some(FileTextState::Failed(reason)) => {
            let retry =
                widgets::secondary(k, "Try again", move |s: &mut App| s.retry_file_text(id, file_size, true)).key("viewer-retry-text");
            col().w_full().h_full().center().child(
                col()
                    .px(24.0)
                    .py(20.0)
                    .gap(10.0)
                    .items_center()
                    .radius(k.radius.lg)
                    .fill(theme::tokens(k).raised)
                    .border(1.0, k.c.border_weak)
                    .child(icon(&icons::FILE_TEXT, k.text_size(26.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(text(reason.clone()).font(k.ty.ui).color(k.c.text_base))
                    .child(retry),
            )
        }
        Some(FileTextState::Loading) | None => col().w_full().h_full().center().child(
            row()
                .px(16.0)
                .py(10.0)
                .gap(8.0)
                .center_y()
                .radius(k.radius.md)
                .fill(theme::tokens(k).raised)
                .border(1.0, k.c.border_weak)
                .child(widgets::busy(k, "Loading file…")),
        ),
    };

    col().w_full().h_full().px(72.0).py(20.0).center().child(el().w_full().max_w(k.text_size(960.0)).h_full().min_h(0.0).child(body))
}

/// Draws the centered card in the viewer for video, audio, PDF, and other files.
fn media_or_file_stage(home: &Home, item: &ViewerItem, k: &Kit) -> El {
    let file = &item.file;
    let type_label = file_type_label(file);
    let size_text = format_bytes(u64::try_from(file.size).unwrap_or(0));
    let can_open = can_open_externally(file);
    let active_dl = home.files.active_download(file.id);
    let meta = match item.duration_secs {
        Some(secs) => format!("{type_label} · {} · {size_text}", format_duration(secs)),
        None => format!("{type_label} · {size_text}"),
    };
    let subtitle = match file.kind {
        FileKind::Video => "Open this video in your default player, or download a copy.",
        FileKind::Audio => "Open this audio file in your default player, or download a copy.",
        FileKind::Pdf => "Open this PDF in your document viewer, or download a copy.",
        _ if can_open => "Open this file in your default app, or download a copy.",
        _ => "Download this file to your computer to inspect it.",
    };

    let mut actions = row().gap(8.0).center_y();
    if active_dl.is_none() {
        let origin = item.origin;
        if can_open {
            let open_file = file.clone();
            actions = actions.child(
                widgets::primary(k, "Open", move |s: &mut App| s.download_workspace_file_from(open_file.clone(), origin, true))
                    .key("viewer-stage-open"),
            );
        }
        let dl_file = file.clone();
        actions = actions.child(
            widgets::secondary(k, "Download", move |s: &mut App| s.download_workspace_file_from(dl_file.clone(), origin, false))
                .key("viewer-stage-download"),
        );
    }

    let badge_side = k.text_size(64.0).min(80.0);
    col().w_full().h_full().px(72.0).center().child(
        col()
            .max_w(k.text_size(440.0))
            .w_full()
            .px(28.0)
            .py(24.0)
            .gap(12.0)
            .items_center()
            .radius(k.radius.lg)
            .fill(theme::tokens(k).raised)
            .border(1.0, k.c.border_weak)
            .shadow(4.0, 20.0, k.c.black.alpha(0.28))
            .child(
                row()
                    .size(badge_side, badge_side)
                    .radius(k.radius.lg)
                    .center()
                    .fill(k.c.layer_02)
                    .border(1.0, k.c.border_weak)
                    .a11y_hidden()
                    .child(icon(icon_for_file(file), k.text_size(28.0)).color(k.c.icon_base)),
            )
            .child(text(file.name.clone()).font(k.text(TextStyle::new(16.0, 600.0))).color(k.c.text_base).wrap().align(rune::Align::Center))
            .child(text(meta).font(k.ty.ui).color(k.c.text_muted))
            .child(text(subtitle).font(k.ty.text_small).color(k.c.text_faint).wrap().align(rune::Align::Center))
            .child(actions),
    )
}

/// Bottom bar for image items showing zoom out, level/fit, zoom in, natural dimensions, and size.
fn bottom_bar(home: &Home, viewer: &FileViewer, item: &ViewerItem, k: &Kit) -> Option<El> {
    if item.file.kind != FileKind::Image {
        return None;
    }
    let file = &item.file;
    let level_pct = format!("{}%", viewer.zoom.level());
    let dims = match (file.width, file.height) {
        (Some(w), Some(h)) => Some(format!("{w} × {h}")),
        _ => home.files.full_images.pixels(file.id).map(|px| {
            let (w, h) = px.size();
            format!("{w} × {h}")
        }),
    };
    let size_text = format_bytes(u64::try_from(file.size).unwrap_or(0));
    let info = match dims {
        Some(d) => format!("{d} · {size_text}"),
        None => size_text,
    };

    let controls = row()
        .key("viewer-zoom-controls")
        .gap(4.0)
        .px(8.0)
        .py(4.0)
        .center_y()
        .radius(k.radius.md)
        .fill(theme::tokens(k).raised)
        .border(1.0, k.c.border_weak)
        .child(
            IconButton::new(&icons::MINUS)
                .variant(IconButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .label("Zoom out")
                .help("Zoom out (-)")
                .disabled(!viewer.zoom.can_zoom_out())
                .on_press(|s: &mut App, tx: &mut Tx| {
                    if let Some(viewer) = s.home.as_mut().and_then(|home| home.files.viewer.as_mut()) {
                        viewer.zoom.zoom_out(tx);
                    }
                })
                .build(k)
                .key("viewer-zoom-out"),
        )
        .child(
            Button::new(format!("Fit ({level_pct})"))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .help("Zoom to fit (0)")
                .on_press(|s: &mut App, tx: &mut Tx| {
                    if let Some(viewer) = s.home.as_mut().and_then(|home| home.files.viewer.as_mut()) {
                        viewer.zoom.fit(tx);
                    }
                })
                .build(k)
                .key("viewer-zoom-fit"),
        )
        .child(
            IconButton::new(&icons::PLUS)
                .variant(IconButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .label("Zoom in")
                .help("Zoom in (+)")
                .disabled(!viewer.zoom.can_zoom_in())
                .on_press(|s: &mut App, tx: &mut Tx| {
                    if let Some(viewer) = s.home.as_mut().and_then(|home| home.files.viewer.as_mut()) {
                        viewer.zoom.zoom_in(tx);
                    }
                })
                .build(k)
                .key("viewer-zoom-in"),
        )
        .child(el().size(1.0, k.text_size(16.0)).mx(4.0).fill(k.c.border_weak))
        .child(text(info).font(k.ty.small).color(k.c.text_muted));

    Some(row().w_full().px(16.0).py(10.0).justify_center().child(controls))
}

/// Handles viewer keyboard shortcuts before focused buttons or panes consume them:
/// - `Escape`: close the viewer
/// - `Left` / `Right`: step to previous / next file (or pan horizontally when zoomed in)
/// - `Up` / `Down`: pan vertically when zoomed in
/// - `[` / `]` / `PageUp` / `PageDown`: always step previous / next file
/// - `+` / `=` / `Cmd+=` / `Ctrl+=`: zoom in
/// - `-` / `_` / `Cmd+-` / `Ctrl+-`: zoom out
/// - `0` / `f` / `Cmd+0` / `Ctrl+0`: fit to window
/// - `1`: actual size (100%)
fn handle_viewer_key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.key == Key::Escape && event.mods == Mods::NONE {
        app.close_file_viewer(tx);
        return true;
    }

    let Some(is_image) = app.home.as_ref().and_then(|h| h.files.viewer.as_ref()).map(|v| v.current().file.kind == FileKind::Image) else {
        return false;
    };
    let zoomed = app.home.as_ref().and_then(|h| h.files.viewer.as_ref()).is_some_and(|v| v.zoom.zoomed());

    // Step through conversation files.
    if event.mods == Mods::NONE {
        match &event.key {
            Key::PageUp => {
                app.step_file_viewer(-1);
                return true;
            }
            Key::PageDown => {
                app.step_file_viewer(1);
                return true;
            }
            Key::Left if !is_image || !zoomed => {
                app.step_file_viewer(-1);
                return true;
            }
            Key::Right if !is_image || !zoomed => {
                app.step_file_viewer(1);
                return true;
            }
            Key::Text(t) if t == "[" => {
                app.step_file_viewer(-1);
                return true;
            }
            Key::Text(t) if t == "]" => {
                app.step_file_viewer(1);
                return true;
            }
            _ => {}
        }
    }

    if !is_image {
        return false;
    }

    // Pan when zoomed in with arrow keys.
    if zoomed && event.mods == Mods::NONE {
        let delta = match event.key {
            Key::Left => Some([KEY_PAN_STEP, 0.0]),
            Key::Right => Some([-KEY_PAN_STEP, 0.0]),
            Key::Up => Some([0.0, KEY_PAN_STEP]),
            Key::Down => Some([0.0, -KEY_PAN_STEP]),
            _ => None,
        };
        if let Some(delta) = delta {
            if let Some(viewer) = app.home.as_mut().and_then(|home| home.files.viewer.as_mut()) {
                viewer.zoom.pan_by(delta, tx);
            }
            return true;
        }
    }

    // Zoom keys: +, =, -, _, 0, f, 1 (with or without Cmd/Ctrl).
    let no_alt = !event.mods.alt;
    let action = match &event.key {
        Key::Text(t) if event.mods == Mods::NONE || (event.mods.shift && !event.mods.cmd && !event.mods.ctrl && !event.mods.alt) => {
            match t.as_str() {
                "+" | "=" => Some(ZoomKey::In),
                "-" | "_" => Some(ZoomKey::Out),
                "0" | "f" | "F" => Some(ZoomKey::Fit),
                "1" => Some(ZoomKey::Actual),
                _ => None,
            }
        }
        Key::Command(c) if no_alt => match c {
            '+' | '=' => Some(ZoomKey::In),
            '-' | '_' => Some(ZoomKey::Out),
            '0' => Some(ZoomKey::Fit),
            '1' => Some(ZoomKey::Actual),
            _ => None,
        },
        _ => None,
    };

    if let Some(action) = action {
        if let Some(viewer) = app.home.as_mut().and_then(|home| home.files.viewer.as_mut()) {
            match action {
                ZoomKey::In => viewer.zoom.zoom_in(tx),
                ZoomKey::Out => viewer.zoom.zoom_out(tx),
                ZoomKey::Fit => viewer.zoom.fit(tx),
                ZoomKey::Actual => viewer.zoom.actual_size(tx),
            }
        }
        return true;
    }
    false
}

/// Zoom action triggered by a keyboard shortcut inside the viewer.
#[derive(Clone, Copy)]
enum ZoomKey {
    /// Step zoom in.
    In,
    /// Step zoom out.
    Out,
    /// Fit image inside the viewer frame.
    Fit,
    /// Zoom to 100% natural pixel size.
    Actual,
}
