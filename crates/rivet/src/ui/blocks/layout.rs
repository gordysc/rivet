//! Responsive block rows for live messages, private answers, snapshots and forms.

use rivet_core::blocks::{Block, BlockImage, ContextElement, SectionAccessory, TextObject, block_id};
use rivet_core::commands::EphemeralMessage;
use rivet_core::message::Message;
use rune::{El, SurfaceFit, col, el, row, text};
use rune_kit::Kit;

use super::{Owner, controls};
use crate::actions::{self, blocks::Dismiss};
use crate::app::{App, Home};
use crate::link_previews::PreviewImageState;
use crate::ui::{markup, time, widgets};

/// The same short fallback for every unsupported tag.
pub(super) const UNKNOWN: &str = "This app item needs a newer version of Rivet.";

/// Plain labels never interpret links or formatting.
pub(super) fn label(t: &TextObject) -> &str {
    t.as_str().unwrap_or(UNKNOWN)
}

/// Only the server's rewritten path may enter the image cache.
fn path(image: &BlockImage) -> Option<&str> {
    let path = image.image.as_deref()?;
    let (root, id) = path.rsplit_once('/')?;
    let uuid = uuid::Uuid::parse_str(id).ok()?;
    if uuid.to_string() != id {
        return None;
    }
    match root {
        "/apps/images" => Some(path),
        "/files" if image.file_id.is_some_and(|file| file.0 == uuid) => Some(path),
        _ => None,
    }
}

/// Collects all three image positions for the bounded preview loader.
pub(crate) fn image_paths(blocks: &[Block]) -> Vec<&str> {
    let mut paths = Vec::new();
    for block in blocks {
        match block {
            Block::Image { image, .. } | Block::Section { accessory: Some(SectionAccessory::Image(image)), .. } => {
                paths.extend(path(image))
            }
            Block::Context { elements, .. } => {
                for element in elements {
                    if let ContextElement::Image(image) = element {
                        paths.extend(path(image));
                    }
                }
            }
            _ => {}
        }
    }
    paths
}

/// A live message uses its own ID even in search results and pins.
pub(crate) fn message(app: &App, home: &Home, k: &Kit, message: &Message) -> El {
    view(app, home, k, Owner::Message(message.id), &message.blocks).max_w(680.)
}

/// The server does not give a snapshot its own interaction endpoint.
pub(crate) fn snapshot(app: &App, home: &Home, k: &Kit, blocks: &[Block]) -> El {
    view(app, home, k, Owner::Snapshot, blocks)
}

/// A private row has no ordinary message actions, reply count or read position.
pub(crate) fn private(app: &App, home: &Home, k: &Kit, m: &EphemeralMessage) -> El {
    let message = m.id;
    let head = row()
        .w_full()
        .flex_wrap()
        .center_y()
        .gap(6.0)
        .child(text(home.member_name(m.author).to_owned()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
        .child(widgets::app_badge(k))
        .child(text(time::clock(m.created_at, &app.zone)).font(k.ty.small).color(k.c.text_muted))
        .child(text("Only you can see this").font(k.ty.text_small_medium).color(k.c.text_accent))
        .child(
            widgets::quiet(k, "Dismiss", move |app: &mut App| actions::run(app, Dismiss { message }, |_| {}))
                .key(format!("dismiss-{message}")),
        );
    col().w_full().px(16.).py(6.).child(
        col()
            .w_full()
            .gap(6.)
            .padding(12.)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1., k.c.border_weak)
            .child(head)
            .child(if m.blocks.is_empty() { markup::view(k, home, &m.text) } else { snapshot(app, home, k, &m.blocks) }),
    )
}

/// A muted item that wraps at any character, including inside long URLs.
pub(super) fn note(k: &Kit, value: &str) -> El {
    text(value.to_owned()).font(k.ty.text_small).color(k.c.text_muted).min_w(0.).wrap_anywhere()
}

/// Renders the app's text format without parsing plain text as markup.
pub(super) fn words(k: &Kit, home: &Home, value: &TextObject) -> El {
    match value {
        TextObject::PlainText { text: raw, .. } => text(raw.clone()).font(k.ty.body).color(k.c.text_base).wrap_anywhere().min_w(0.),
        TextObject::Mrkdwn { text, .. } => markup::view(k, home, text),
        TextObject::Unknown => note(k, UNKNOWN),
    }
}

/// Keeps the image inside its column, with a readable alternative on every failure path.
fn picture(app: &App, home: &Home, k: &Kit, image: &BlockImage, height: f32) -> El {
    if app.preferences.show_link_previews
        && app.preferences.show_link_preview_images
        && let Some(PreviewImageState::Ready(pixels)) = path(image).and_then(|path| home.link_previews.state(path))
    {
        let (w, h) = pixels.size();
        return el()
            .key("app-image")
            .w_full()
            .max_w(height * w as f32 / h.max(1) as f32)
            .h(height)
            .clip_rounded(k.radius.md)
            .pixels_fit(pixels, SurfaceFit::Fit)
            .role("image")
            .label(image.alt_text.clone());
    }
    note(k, &image.alt_text).key("app-image-alt")
}

/// Lays out groups in source order. Rune measures the wrapped rows at the actual pane width.
pub(super) fn view(app: &App, home: &Home, k: &Kit, owner: Owner, blocks: &[Block]) -> El {
    let mut body = col().w_full().min_w(0.).gap(10.);
    for (index, block) in blocks.iter().enumerate() {
        let id = block_id(block).unwrap_or_default();
        let mut part = col().w_full().min_w(0.).gap(6.).key(format!("app-block-{index}"));
        match block {
            Block::Header { text: title, .. } => {
                part = part
                    .child(text(label(title).to_owned()).font(k.text(widgets::TITLE)).color(k.c.text_base).wrap_anywhere().role("heading"))
            }
            Block::Divider { .. } => part = part.child(el().w_full().h(1.).fill(k.c.border_weak)),
            Block::Section { text, fields, accessory, .. } => {
                let mut content = col().min_w(0.).gap(6.);
                if let Some(t) = text {
                    content = content.child(words(k, home, t).key("section-text"));
                }
                if !fields.is_empty() {
                    let mut grid = row().w_full().min_w(0.).gap(8.).flex_wrap();
                    for (i, t) in fields.iter().enumerate() {
                        grid = grid.child(col().key(format!("field-{i}")).w(160.).grow(1.).min_w(0.).child(words(k, home, t)));
                    }
                    content = content.child(grid.key("fields"));
                }
                if let Some(accessory) = accessory {
                    let item = match accessory {
                        SectionAccessory::Image(img) => picture(app, home, k, img, 80.),
                        _ => controls::view(home, k, owner, id, controls::accessory(accessory), None, true),
                    };
                    part = part
                        .child(row().w_full().gap(10.).flex_wrap().center_y().child(content.w(280.).grow(1.)).child(item.key("accessory")));
                } else {
                    part = part.child(content.w_full());
                }
            }
            Block::Context { elements, .. } => {
                let mut line = row().w_full().gap(6.).center_y().flex_wrap();
                for (i, e) in elements.iter().enumerate() {
                    let item = match e {
                        ContextElement::Image(img) => picture(app, home, k, img, 24.),
                        ContextElement::PlainText { text, .. } => note(k, text),
                        ContextElement::Mrkdwn { text, .. } => markup::view(k, home, text),
                        ContextElement::Unknown => note(k, UNKNOWN),
                    };
                    line = line.child(item.key(format!("context-{i}")));
                }
                part = part.child(line);
            }
            Block::Image { image, title, .. } => {
                if let Some(t) = title {
                    part = part.child(words(k, home, t).key("image-title"));
                }
                part = part.child(picture(app, home, k, image, 132.));
            }
            Block::Actions { elements, .. } => {
                let mut line = row().w_full().min_w(0.).gap(10.).flex_wrap().center_y();
                for (i, e) in elements.iter().enumerate() {
                    line = line.child(controls::view(home, k, owner, id, controls::action(e), None, true).key(format!("control-{i}")));
                }
                part = part.child(line);
            }
            Block::Input { label: title, element, hint, optional, dispatch_action, .. } => {
                let mut name = label(title).to_owned();
                if *optional {
                    name.push_str(" (optional)");
                }
                part = part.child(text(name.clone()).font(k.ty.ui_medium).color(k.c.text_base).wrap_anywhere()).child(controls::view(
                    home,
                    k,
                    owner,
                    id,
                    controls::input(element),
                    Some(&name),
                    *dispatch_action || matches!(owner, Owner::Message(_)),
                ));
                if let Some(t) = hint {
                    part = part.child(note(k, label(t)).key("hint"));
                }
                if let Owner::Modal(..) = owner
                    && let Some(error) = home.blocks.dialog.as_ref().and_then(|f| f.errors.get(id))
                {
                    part = part.child(widgets::problem(k, error).key("field-error").role("alert"));
                }
            }
            Block::Unknown => part = part.child(note(k, UNKNOWN)),
        }
        body = body.child(part);
    }
    body
}
