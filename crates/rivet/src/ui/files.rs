//! Message file displays: aspect-locked image grids, syntax-highlighted text and code snippets,
//! video and audio cards, and document/file cards with inline download progress and cancel.
//!
//! All colours come from [`Kit`] and [`theme::Tokens`]. Full-resolution images are never fetched
//! here; message tiles draw only server thumbnails and open the viewer for full resolution.

use rivet_core::file::{File, FileKind};
use rivet_core::{ChannelId, MessageId};
use rune::{Color, El, Icon, Span, SurfaceFit, TextStyle, Tx, col, el, icon, rich, row, text};
use rune_kit::syntax::{Highlighter, Paint, SyntaxTheme};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Progress, Spinner};

use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::files::{
    ActiveDownload, FileImageState, FileOrigin, FileTextState, MAX_SNIPPET_BYTES, SNIPPET_COLLAPSED_LINES, SNIPPET_EXPANDED_LINES,
    can_open_externally, file_type_label, format_duration, single_image_box, syntax_language,
};
use crate::ui::widgets;
use crate::{icons, theme};

/// Returns the Lucide icon matching a [`File`], distinguishing archives and code files.
#[must_use]
pub fn icon_for_file(file: &File) -> &'static Icon {
    let ext = file.name.rsplit_once('.').map(|(_, e)| e.trim().to_ascii_lowercase());
    match file.kind {
        FileKind::Image => &icons::IMAGE,
        FileKind::Video => &icons::FILM,
        FileKind::Audio => &icons::MUSIC,
        FileKind::Pdf => &icons::FILE_TEXT,
        FileKind::Text => {
            if syntax_language(file).is_some() {
                &icons::CODE
            } else {
                &icons::FILE_TEXT
            }
        }
        FileKind::Other => match ext.as_deref() {
            Some("zip" | "tar" | "gz" | "tgz" | "7z" | "rar" | "xz" | "zst") => &icons::ARCHIVE,
            Some("xlsx" | "ods") => &icons::SHEET,
            Some("pptx" | "odp") => &icons::SLIDES,
            Some("docx" | "odt" | "rtf") => &icons::FILE_TEXT,
            _ => &icons::FILE,
        },
    }
}

/// The ink for a [`File`]'s icon, so a person can find a kind of file by its colour. A file of no
/// particular kind is grey.
#[must_use]
pub fn ink_for_file(k: &Kit, file: &File) -> Color {
    let ext = file.name.rsplit_once('.').map(|(_, e)| e.trim().to_ascii_lowercase());
    let hue = match file.kind {
        FileKind::Image => 300.0,
        FileKind::Video => 350.0,
        FileKind::Audio => 75.0,
        FileKind::Pdf => 25.0,
        FileKind::Text => 250.0,
        FileKind::Other => match ext.as_deref() {
            Some("xlsx" | "ods") => 150.0,
            Some("pptx" | "odp") => 50.0,
            Some("docx" | "odt" | "rtf") => 250.0,
            Some("zip" | "tar" | "gz" | "tgz" | "7z" | "rar" | "xz" | "zst") => 100.0,
            _ => return k.c.icon_muted,
        },
    };
    theme::hue_ink(k, hue)
}

/// Context telling [`message_files`] where a message sits so clicking a file opens the viewer
/// with the conversation's files and "Show in channel" metadata.
#[derive(Clone, Copy, Debug)]
pub struct MessageContext {
    /// Channel containing the message.
    pub channel: ChannelId,
    /// Thread root message when inside a thread, or `None` for the main channel timeline.
    pub thread: Option<MessageId>,
    /// Exact message origin for fallback single-item viewer launches.
    pub origin: Option<FileOrigin>,
    /// Key prefix differentiating transcript, pin, and forward surfaces so keys stay unique.
    pub key_prefix: &'static str,
    /// Whether this surface is a compact preview (such as a pin or forwarded message) where rich
    /// code snippets stay concise.
    pub compact: bool,
}

/// Draws all attached files of a confirmed message: an aspect-locked image grid (when images are
/// present) followed by text/code snippet cards, video/audio cards, and other file cards.
#[must_use]
pub fn message_files(home: &Home, k: &Kit, files: &[File], ctx: MessageContext) -> El {
    let mut images: Vec<&File> = Vec::new();
    let mut others: Vec<&File> = Vec::new();
    for file in files {
        if file.kind == FileKind::Image {
            images.push(file);
        } else {
            others.push(file);
        }
    }

    let mut stack =
        col().key(format!("{}-files", ctx.key_prefix)).role("list").label("Attached files").w_full().min_w(0.0).gap(if ctx.compact {
            6.0
        } else {
            8.0
        });

    if !images.is_empty() {
        stack = stack.child(image_group(home, k, &images, ctx));
    }
    for file in others {
        let card = match file.kind {
            FileKind::Text => text_snippet_card(home, k, file, ctx),
            FileKind::Video | FileKind::Audio => media_card(home, k, file, ctx),
            FileKind::Pdf | FileKind::Other | FileKind::Image => file_card(home, k, file, ctx),
        };
        stack = stack.child(card);
    }
    stack
}

/// Draws either a single aspect-locked image or a tidy multi-image gallery grid.
fn image_group(home: &Home, k: &Kit, images: &[&File], ctx: MessageContext) -> El {
    if images.len() == 1 {
        let file = images[0];
        let (w, h) = single_image_box(file, ctx.compact);
        return image_tile(home, k, file, w, h, SurfaceFit::Fit, ctx);
    }

    // 2 or 4 images look balanced in 2 columns; 3, 5, 6+ pack neatly in 3 columns.
    let cols = if images.len() == 2 || images.len() == 4 { 2 } else { 3 };
    let gap = if ctx.compact { 4.0 } else { 6.0 };
    let tile_w: f32 = match (cols, ctx.compact) {
        (2, false) => 178.0,
        (2, true) => 140.0,
        (_, false) => 144.0,
        (_, true) => 116.0,
    };
    let tile_h = (tile_w * 0.78).round();

    let mut grid = col().key(format!("{}-image-grid", ctx.key_prefix)).gap(gap).self_start();
    for chunk in images.chunks(cols) {
        let mut line = row().gap(gap);
        for file in chunk {
            line = line.child(image_tile(home, k, file, tile_w, tile_h, SurfaceFit::Fill, ctx));
        }
        grid = grid.child(line);
    }
    grid
}

/// Draws one reserved-size image tile with calm loading, failed, no-thumbnail, and ready states.
fn image_tile(home: &Home, k: &Kit, file: &File, width: f32, height: f32, fit: SurfaceFit, ctx: MessageContext) -> El {
    let id = file.id;
    let key = format!("{}-img-{id}", ctx.key_prefix);
    let size_text = format_bytes(u64::try_from(file.size).unwrap_or(0));
    let return_key = key.clone();
    let state = if file.has_thumbnail { home.files.thumbs.state(id) } else { None };

    let mut frame = el()
        .key(key)
        .role("button")
        .label(format!("View image {}, {size_text}", file.name))
        .help(format!("{} ({size_text})", file.name))
        .size(width, height)
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut App, tx: &mut Tx| {
            s.open_file_viewer_from_message(ctx.channel, ctx.thread, id, Some(return_key.clone()), tx);
        });

    match state {
        Some(FileImageState::Ready(pixels)) => {
            frame = frame.pixels_fit(pixels, fit);
        }
        Some(FileImageState::Failed) => {
            let retry = Button::new("Try again")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.retry_file_thumbnail(id))
                .build(k)
                .key(format!("{}-img-retry-{id}", ctx.key_prefix));
            frame = frame.fill(k.c.layer_01).center().child(
                col()
                    .items_center()
                    .gap(4.0)
                    .px(10.0)
                    .child(icon(&icons::IMAGE, k.text_size(18.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(text("Couldn't load preview").font(k.ty.small).color(k.c.text_muted).truncate())
                    .child(retry),
            );
        }
        Some(FileImageState::Loading) => {
            frame = frame.center().child(
                col()
                    .items_center()
                    .gap(6.0)
                    .px(10.0)
                    .child(Spinner::new().size(k.text_size(16.0)).color(k.c.icon_muted).build(k))
                    .child(text("Loading preview…").font(k.ty.small).color(k.c.text_faint).truncate()),
            );
        }
        None => {
            // Either no thumbnail exists on the server or the fetch hasn't been scheduled yet.
            let sub = if file.has_thumbnail { "Loading preview…".to_owned() } else { format!("Open to view · {size_text}") };
            frame = frame.fill(k.c.layer_01).center().child(
                col()
                    .items_center()
                    .gap(4.0)
                    .px(10.0)
                    .max_w(width - 12.0)
                    .child(icon(&icons::IMAGE, k.text_size(18.0)).color(k.c.icon_muted).a11y_hidden())
                    .child(text(file.name.clone()).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
                    .child(text(sub).font(k.ty.small).color(k.c.text_muted).truncate()),
            );
        }
    }

    frame
}

/// Draws a syntax-highlighted text or code preview card inside a message with Copy, Show more,
/// View full file, and Download actions.
fn text_snippet_card(home: &Home, k: &Kit, file: &File, ctx: MessageContext) -> El {
    let id = file.id;
    let file_size = file.size;
    let lang = syntax_language(file);
    let type_label = file_type_label(file);
    let size_text = format_bytes(u64::try_from(file.size).unwrap_or(0));
    let expanded = home.files.is_snippet_expanded(id);
    let state = home.files.texts.state(id);
    let active_dl = home.files.active_download(id);
    let card_key = format!("{}-text-{id}", ctx.key_prefix);
    let open_key = format!("{}-text-open-{id}", ctx.key_prefix);

    let copy_text = match state {
        Some(FileTextState::Ready(content)) => Some(content.text.clone()),
        _ => None,
    };

    let mut header_actions = row().gap(4.0).center_y();
    if let Some(to_copy) = copy_text {
        header_actions = header_actions.child(
            IconButton::new(&icons::COPY)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .label(format!("Copy {}", file.name))
                .help("Copy")
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    tx.copy(&to_copy);
                    s.toast("Copied.");
                })
                .build(k)
                .key(format!("{}-text-copy-{id}", ctx.key_prefix)),
        );
    }
    let open_return = open_key.clone();
    header_actions = header_actions.child(
        IconButton::new(&icons::EYE)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label(format!("View full file {}", file.name))
            .help("View full file")
            .on_press(move |s: &mut App, tx: &mut Tx| {
                s.open_file_viewer_from_message(ctx.channel, ctx.thread, id, Some(open_return.clone()), tx);
            })
            .build(k)
            .key(open_key),
    );
    if active_dl.is_none() {
        let dl_file = file.clone();
        header_actions = header_actions.child(
            IconButton::new(&icons::DOWNLOAD)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .label(format!("Download {}", file.name))
                .help("Download")
                .on_press(move |s: &mut App| s.download_workspace_file_from(dl_file.clone(), ctx.origin, false))
                .build(k)
                .key(format!("{}-text-dl-{id}", ctx.key_prefix)),
        );
    }

    let title_return = card_key.clone();
    let title_btn = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .px(4.0)
        .py(2.0)
        .role("button")
        .label(format!("Open {} in viewer", file.name))
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut App, tx: &mut Tx| {
            s.open_file_viewer_from_message(ctx.channel, ctx.thread, id, Some(title_return.clone()), tx);
        })
        .child(icon(icon_for_file(file), k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden())
        .child(text(file.name.clone()).font(k.ty.text_small_medium).color(k.c.text_base).truncate().shrink().min_w(0.0))
        .child(text(format!("{type_label} · {size_text}")).font(k.ty.small).color(k.c.text_faint).truncate());

    let header = row()
        .w_full()
        .min_w(0.0)
        .px(10.0)
        .py(if ctx.compact { 5.0 } else { 7.0 })
        .gap(6.0)
        .center_y()
        .fill(k.c.layer_02)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(title_btn)
        .child(header_actions);

    let mut card = col()
        .key(card_key)
        .role("listitem")
        .label(format!("{}, {type_label}, {size_text}", file.name))
        .w_full()
        .max_w(k.text_size(520.0))
        .min_w(0.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(header);

    match state {
        Some(FileTextState::Ready(content)) => {
            let total_lines = content.text.lines().count().max(1);
            let limit_lines = if expanded { SNIPPET_EXPANDED_LINES } else { SNIPPET_COLLAPSED_LINES };
            let shown_lines = total_lines.min(limit_lines);
            let code_el = highlighted_code_block(k, &content.text, lang, Some(shown_lines));
            card = card.child(el().w_full().min_w(0.0).px(10.0).py(8.0).child(code_el));

            let has_more_lines = total_lines > SNIPPET_COLLAPSED_LINES || content.truncated;
            if has_more_lines {
                let mut footer = row()
                    .w_full()
                    .min_w(0.0)
                    .px(10.0)
                    .py(5.0)
                    .gap(8.0)
                    .center_y()
                    .justify_between()
                    .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
                    .fill(k.c.layer_02);
                let mut left_actions = row().gap(8.0).center_y();
                if total_lines > SNIPPET_COLLAPSED_LINES {
                    let toggle_label = if expanded { "Show less" } else { "Show more" };
                    left_actions = left_actions.child(
                        Button::new(toggle_label)
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut App| {
                                if let Some(home) = &mut s.home {
                                    home.files.toggle_snippet_expanded(id);
                                }
                            })
                            .build(k)
                            .key(format!("{}-text-toggle-{id}", ctx.key_prefix)),
                    );
                }
                if total_lines > SNIPPET_EXPANDED_LINES || content.truncated {
                    let viewer_return = format!("{}-text-full-{id}", ctx.key_prefix);
                    let viewer_key = viewer_return.clone();
                    left_actions = left_actions.child(
                        Button::new("View full file")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut App, tx: &mut Tx| {
                                s.open_file_viewer_from_message(ctx.channel, ctx.thread, id, Some(viewer_return.clone()), tx);
                            })
                            .build(k)
                            .key(viewer_key),
                    );
                }
                let summary = if content.truncated {
                    format!("Preview of first {}", format_bytes(MAX_SNIPPET_BYTES as u64))
                } else {
                    format!("{shown_lines} of {total_lines} lines")
                };
                footer = footer.child(left_actions).child(text(summary).font(k.ty.small).color(k.c.text_faint).truncate());
                card = card.child(footer);
            }
        }
        Some(FileTextState::Failed(reason)) => {
            card = card.child(
                row()
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .gap(8.0)
                    .center_y()
                    .child(text(reason.clone()).font(k.ty.text_small).color(k.c.text_muted).grow(1.0).min_w(0.0).truncate())
                    .child(
                        Button::new("Try again")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut App| s.retry_file_text(id, file_size, false))
                            .build(k)
                            .key(format!("{}-text-retry-{id}", ctx.key_prefix)),
                    ),
            );
        }
        Some(FileTextState::Loading) | None => {
            card = card.child(row().w_full().px(10.0).py(10.0).child(widgets::busy(k, "Loading preview…")));
        }
    }

    if let Some(dl) = active_dl {
        card = card.child(download_progress_bar(k, dl, file.name.as_str(), ctx.key_prefix));
    }
    card
}

/// Draws a video or audio card with type, length if known, size, Open, and Download actions.
fn media_card(home: &Home, k: &Kit, file: &File, ctx: MessageContext) -> El {
    let id = file.id;
    let is_video = file.kind == FileKind::Video;
    let type_label = file_type_label(file);
    let size_text = format_bytes(u64::try_from(file.size).unwrap_or(0));
    let duration = home.files.durations.get(&id).copied();
    let meta = match duration {
        Some(secs) => format!("{type_label} · {} · {size_text}", format_duration(secs)),
        None => format!("{type_label} · {size_text}"),
    };
    let active_dl = home.files.active_download(id);
    let can_open = can_open_externally(file);
    let card_key = format!("{}-media-{id}", ctx.key_prefix);
    let badge_side = k.text_size(if ctx.compact { 34.0 } else { 42.0 }).min(52.0);
    let icon_side = k.text_size(if ctx.compact { 17.0 } else { 20.0 }).min(26.0);
    let icon_color = if is_video { theme::tokens(k).copper } else { k.c.text_accent };

    let info_return = card_key.clone();
    let info_btn = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(10.0)
        .center_y()
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .px(4.0)
        .py(2.0)
        .role("button")
        .label(format!("Inspect {}, {meta}", file.name))
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut App, tx: &mut Tx| {
            s.open_file_viewer_from_message(ctx.channel, ctx.thread, id, Some(info_return.clone()), tx);
        })
        .child(
            row()
                .size(badge_side, badge_side)
                .radius(k.radius.md)
                .center()
                .fill(k.c.layer_02)
                .border(1.0, k.c.border_weak)
                .a11y_hidden()
                .child(icon(icon_for_file(file), icon_side).color(icon_color)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(file.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .child(text(meta.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate()),
        );

    let mut top = row()
        .w_full()
        .min_w(0.0)
        .px(if ctx.compact { 8.0 } else { 10.0 })
        .py(if ctx.compact { 6.0 } else { 8.0 })
        .gap(8.0)
        .center_y()
        .child(info_btn);

    if active_dl.is_none() {
        let mut actions = row().gap(4.0).center_y();
        if can_open {
            let open_file = file.clone();
            actions = actions.child(
                Button::new("Open")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| s.download_workspace_file_from(open_file.clone(), ctx.origin, true))
                    .build(k)
                    .key(format!("{}-open-{id}", ctx.key_prefix)),
            );
        }
        let dl_file = file.clone();
        actions = actions.child(
            Button::new("Download")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.download_workspace_file_from(dl_file.clone(), ctx.origin, false))
                .build(k)
                .key(format!("{}-download-{id}", ctx.key_prefix)),
        );
        top = top.child(actions);
    }

    let mut card = col()
        .key(card_key)
        .role("listitem")
        .label(format!("{}, {meta}", file.name))
        .w_full()
        .max_w(k.text_size(460.0))
        .min_w(0.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(top);

    if let Some(dl) = active_dl {
        card = card.child(download_progress_bar(k, dl, file.name.as_str(), ctx.key_prefix));
    }
    card
}

/// Draws a PDF or general file card with type icon, name, size, conditional Open (never for
/// runnable types), and Download (with progress + Cancel when active).
fn file_card(home: &Home, k: &Kit, file: &File, ctx: MessageContext) -> El {
    let id = file.id;
    let type_label = file_type_label(file);
    let size_text = format_bytes(u64::try_from(file.size).unwrap_or(0));
    let meta = format!("{type_label} · {size_text}");
    let can_open = can_open_externally(file);
    let active_dl = home.files.active_download(id);
    let card_key = format!("{}-file-{id}", ctx.key_prefix);
    let badge_side = k.text_size(if ctx.compact { 30.0 } else { 36.0 }).min(46.0);
    let icon_side = k.text_size(if ctx.compact { 15.0 } else { 17.0 }).min(22.0);

    let info_return = card_key.clone();
    let info_btn = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(10.0)
        .center_y()
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .px(4.0)
        .py(2.0)
        .role("button")
        .label(format!("Inspect {}, {meta}", file.name))
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut App, tx: &mut Tx| {
            s.open_file_viewer_from_message(ctx.channel, ctx.thread, id, Some(info_return.clone()), tx);
        })
        .child(
            row()
                .size(badge_side, badge_side)
                .radius(k.radius.sm)
                .center()
                .fill(k.c.layer_02)
                .a11y_hidden()
                .child(icon(icon_for_file(file), icon_side).color(k.c.icon_muted)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(text(file.name.clone()).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
                .child(text(meta.clone()).font(k.ty.small).color(k.c.text_muted).truncate()),
        );

    let mut top = row()
        .w_full()
        .min_w(0.0)
        .px(if ctx.compact { 8.0 } else { 10.0 })
        .py(if ctx.compact { 6.0 } else { 8.0 })
        .gap(8.0)
        .center_y()
        .child(info_btn);

    if active_dl.is_none() {
        let mut actions = row().gap(4.0).center_y();
        if can_open {
            let open_file = file.clone();
            actions = actions.child(
                Button::new("Open")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| s.download_workspace_file_from(open_file.clone(), ctx.origin, true))
                    .build(k)
                    .key(format!("{}-open-{id}", ctx.key_prefix)),
            );
        }
        let dl_file = file.clone();
        actions = actions.child(
            Button::new("Download")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.download_workspace_file_from(dl_file.clone(), ctx.origin, false))
                .build(k)
                .key(format!("{}-download-{id}", ctx.key_prefix)),
        );
        top = top.child(actions);
    }

    let mut card = col()
        .key(card_key)
        .role("listitem")
        .label(format!("{}, {meta}", file.name))
        .w_full()
        .max_w(k.text_size(460.0))
        .min_w(0.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(top);

    if let Some(dl) = active_dl {
        card = card.child(download_progress_bar(k, dl, file.name.as_str(), ctx.key_prefix));
    }
    card
}

/// Draws an inline download progress strip with received/total label and a Cancel button.
#[must_use]
pub fn download_progress_bar(k: &Kit, dl: &ActiveDownload, file_name: &str, key_prefix: &str) -> El {
    let file_id = dl.file;
    let frac = dl.fraction();
    let verb = if dl.open_after { "Opening" } else { "Downloading" };
    let status = match (frac, dl.total) {
        (Some(f), Some(total)) => {
            let pct = (f * 100.0).round() as u32;
            format!("{verb}… {pct}% ({} / {})", format_bytes(dl.received), format_bytes(total))
        }
        _ => format!("{verb}… {}", format_bytes(dl.received)),
    };
    let bar = Progress::new(frac)
        .height(4.0)
        .color(theme::tokens(k).copper)
        .track_color(k.c.layer_03)
        .build(k)
        .label(format!("{verb} {file_name}"))
        .key(format!("{key_prefix}-dl-progress-{file_id}"));
    let cancel = Button::new("Cancel")
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut App| s.cancel_file_download(file_id))
        .build(k)
        .key(format!("{key_prefix}-dl-cancel-{file_id}"));

    row()
        .key(format!("{key_prefix}-dl-bar-{file_id}"))
        .w_full()
        .min_w(0.0)
        .px(10.0)
        .py(6.0)
        .gap(10.0)
        .center_y()
        .fill(k.c.layer_02)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .child(col().grow(1.0).min_w(0.0).gap(4.0).child(text(status).font(k.ty.small).color(k.c.text_muted).truncate()).child(bar))
        .child(cancel)
}

/// Renders syntax-highlighted monospace code lines with line numbers, optionally capped at
/// `max_lines` for inline message snippets.
#[must_use]
pub fn highlighted_code_block(k: &Kit, source: &str, lang: Option<&str>, max_lines: Option<usize>) -> El {
    let syntax_theme = SyntaxTheme::from_kit(k);
    let highlights = Highlighter::builtin().highlight(lang, source);
    let mono = TextStyle { line_height: 19.0, ..k.ty.mono };
    let line_num_font = TextStyle { line_height: 19.0, ..k.ty.small }.features("'tnum' 1");

    // Slice source line-by-line while keeping original byte offsets so highlights align cleanly.
    // Trim a single trailing newline so standard LF-terminated files do not render a blank extra row.
    let body = source.strip_suffix('\n').unwrap_or(source);
    let mut lines: Vec<(usize, usize, &str)> = Vec::new();
    let mut offset = 0;
    for raw_line in body.split('\n') {
        let trimmed = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let start = offset;
        let end = start + trimmed.len();
        lines.push((start, end, trimmed));
        offset += raw_line.len() + 1;
        if let Some(cap) = max_lines
            && lines.len() >= cap
        {
            break;
        }
    }
    if lines.is_empty() {
        lines.push((0, 0, ""));
    }

    let gutter_digits = lines.len().to_string().len().max(2);
    let gutter_w = k.text_size(8.0 * gutter_digits as f32 + 12.0);

    let mut stack = col().w_full().min_w(0.0).gap(0.0);
    let mut hl_cursor = 0;

    for (idx, &(line_start, line_end, line_text)) in lines.iter().enumerate() {
        // Advance highlight cursor past tokens ending before this line.
        while hl_cursor < highlights.len() && highlights[hl_cursor].0.end <= line_start {
            hl_cursor += 1;
        }
        let mut spans: Vec<Span> = Vec::new();
        let mut j = hl_cursor;
        while j < highlights.len() {
            let (range, paint) = &highlights[j];
            if range.start >= line_end {
                break;
            }
            let s = range.start.max(line_start) - line_start;
            let e = range.end.min(line_end) - line_start;
            if s < e && line_text.is_char_boundary(s) && line_text.is_char_boundary(e) {
                let color = match *paint {
                    Paint::Kind(kind) => syntax_theme.color(kind),
                    Paint::Color(color) => color,
                };
                spans.push(Span::new(s, e).color(color));
            }
            if range.end > line_end {
                break;
            }
            j += 1;
        }

        let code_el = if line_text.is_empty() {
            text(" ").font(mono).color(k.c.text_base)
        } else if spans.is_empty() {
            text(line_text.to_owned()).font(mono).color(k.c.text_base).selectable(true).wrap_anywhere().grow(1.0).min_w(0.0)
        } else {
            rich(line_text.to_owned(), spans).font(mono).color(k.c.text_base).selectable(true).wrap_anywhere().grow(1.0).min_w(0.0)
        };

        stack = stack.child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(10.0)
                .child(
                    text((idx + 1).to_string()).font(line_num_font).color(k.c.text_faint).w(gutter_w).align(rune::Align::End).a11y_hidden(),
                )
                .child(code_el),
        );
    }
    stack
}
