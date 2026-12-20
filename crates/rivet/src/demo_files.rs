//! Deterministic demo scenes for message file grids, syntax-highlighted code snippets, video/audio
//! and document cards, loading/failed/downloading states, the full-window file viewer, and the
//! workspace file browser.
//!
//! All pictures are generated in memory via [`demo_file_image`] with zero network requests.

use jiff::SignedDuration;
use rivet_core::event::Mentions;
use rivet_core::file::{File, FileKind};
use rivet_core::message::{Message, MessageKind};
use rivet_core::{ChannelId, Event, EventSeq, FileId, MemberId, MessageId};
use rune::TextEdit;
use uuid::Uuid;

use crate::app::App;
use crate::files::{
    BrowserFile, DemoFileArt, FileBrowserLayout, FileOrigin, FileViewer, MAX_SNIPPET_BYTES, MAX_VIEWER_TEXT_BYTES, TextContent, ViewerItem,
    demo_file_image,
};

/// Sample Rust source file shown in code snippet and text viewer demo scenes.
const DEMO_RUST_CODE: &str = r#"//! Thermal fan curve controller for Mk2 enclosures.

/// Fan target duty cycle computed from junction temperature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanTarget {
    /// Percentage speed in `0..=100`.
    pub duty_percent: u8,
    /// Whether the over-temperature warning LED should blink.
    pub alert: bool,
}

/// Computes the target fan speed for `temp_c` degrees Celsius.
pub fn compute_target(temp_c: f32, quiet_mode: bool) -> FanTarget {
    if temp_c >= 82.0 {
        return FanTarget { duty_percent: 100, alert: true };
    }
    let ceiling = if quiet_mode { 65.0 } else { 90.0 };
    let ratio = ((temp_c - 38.0) / 40.0).clamp(0.0, 1.0);
    let duty = (20.0 + ratio * (ceiling - 20.0)).round() as u8;
    FanTarget { duty_percent: duty, alert: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_temp_triggers_full_speed_and_alert() {
        let target = compute_target(84.5, true);
        assert_eq!(target, FanTarget { duty_percent: 100, alert: true });
    }
}
"#;

/// Builds a deterministic demo UUID for file scenes.
fn demo_uuid(kind: u128, n: u128) -> Uuid {
    Uuid::from_u128(0x0197_a5f0_0000_7000_8000_0000_0000_0000 | (kind << 32) | n)
}

/// Builds a deterministic [`File`] for demo scenes.
#[expect(clippy::too_many_arguments, reason = "concise internal fixture builder for demo scenes")]
fn demo_file(
    n: u128,
    name: &str,
    size: i64,
    media_type: &str,
    kind: FileKind,
    dims: Option<(i32, i32)>,
    has_thumbnail: bool,
    uploaded_by: MemberId,
    created_at: jiff::Timestamp,
) -> File {
    File {
        id: FileId(demo_uuid(40, n)),
        name: name.to_owned(),
        size,
        media_type: media_type.to_owned(),
        kind,
        width: dims.map(|(w, _)| w),
        height: dims.map(|(_, h)| h),
        has_thumbnail,
        uploaded_by,
        created_at,
    }
}

/// Posts a confirmed demo message with attached files into the open channel.
fn post_demo_message(app: &mut App, seq: i64, msg_n: u128, author: MemberId, text: &str, mins_ago: i64, files: Vec<File>) -> Message {
    let channel = app.home.as_ref().and_then(|h| h.channel()).map(|c| c.id).unwrap_or_else(ChannelId::new);
    let created_at = app.now.saturating_sub(SignedDuration::from_mins(mins_ago)).unwrap_or(app.now);
    let msg = Message {
        id: MessageId(demo_uuid(41, msg_n)),
        channel,
        seq: EventSeq(seq),
        author,
        kind: MessageKind::Text,
        text: text.to_owned(),
        blocks: Vec::new(),
        thread: None,
        broadcast: false,
        edited_at: None,
        deleted: false,
        reactions: Vec::new(),
        replies: None,
        files,
        forwarded: None,
        previews: Vec::new(),
        created_at,
    };
    if let Some(home) = &mut app.home {
        let origin = FileOrigin::from_message(&msg);
        for f in &msg.files {
            home.files.record_origin(f.id, origin);
        }
        home.store.apply(EventSeq(seq), Event::MessagePosted { message: msg.clone(), mentions: Mentions::default(), nonce: None });
    }
    msg
}

/// Resolves the first three demo members (reader, teammate A, teammate B) deterministically by ID.
fn demo_authors(app: &App) -> (MemberId, MemberId, MemberId) {
    let Some(home) = &app.home else {
        let id = MemberId::new();
        return (id, id, id);
    };
    let me = home.store.me().id;
    let mut others: Vec<MemberId> = home.store.members().filter(|m| m.id != me).map(|m| m.id).collect();
    others.sort_unstable();
    let a = others.first().copied().unwrap_or(me);
    let b = others.get(1).copied().unwrap_or(a);
    (me, a, b)
}

/// Message stream showing a single portrait image in its reserved aspect shape and a tidy 3-image
/// gallery grid.
pub fn files_gallery_scene(app: &mut App) {
    let (maya, tomas, yuki) = demo_authors(app);
    let now = app.now;
    let mins = |m| now.saturating_sub(SignedDuration::from_mins(m)).unwrap_or(now);

    let portrait = demo_file(30, "enclosure-portrait.jpg", 890_000, "image/jpeg", FileKind::Image, Some((450, 600)), true, yuki, mins(9));
    let img_a = demo_file(1, "alpine-enclosure-render.png", 1_420_000, "image/png", FileKind::Image, Some((640, 480)), true, yuki, mins(4));
    let img_b = demo_file(2, "mk2-board-layout.png", 980_000, "image/png", FileKind::Image, Some((720, 405)), true, tomas, mins(4));
    let img_c = demo_file(3, "dashboard-metrics.png", 640_000, "image/png", FileKind::Image, Some((640, 480)), true, maya, mins(4));

    if let Some(home) = &mut app.home {
        home.files.thumbs.seed_ready(portrait.id, demo_file_image(DemoFileArt::StudioPortrait));
        home.files.thumbs.seed_ready(img_a.id, demo_file_image(DemoFileArt::AlpineDusk));
        home.files.thumbs.seed_ready(img_b.id, demo_file_image(DemoFileArt::BoardLayout));
        home.files.thumbs.seed_ready(img_c.id, demo_file_image(DemoFileArt::InterfaceMock));
        home.files.bump();
    }

    post_demo_message(app, 1_018, 30, yuki, "First studio shot of the brushed aluminum front bezel:", 9, vec![portrait]);
    post_demo_message(
        app,
        1_019,
        31,
        tomas,
        "And the full set of renders, board layout, and thermal telemetry:",
        4,
        vec![img_a, img_b, img_c],
    );
    app.changed();
}

/// Message stream showing an aspect-locked 3-image gallery grid, a highlighted Rust code snippet,
/// video and audio cards, a PDF document card, and an executable script card (download only).
pub fn files_messages_scene(app: &mut App) {
    let (maya, tomas, yuki) = demo_authors(app);
    let now = app.now;
    let mins = |m| now.saturating_sub(SignedDuration::from_mins(m)).unwrap_or(now);

    let img_a =
        demo_file(1, "alpine-enclosure-render.png", 1_420_000, "image/png", FileKind::Image, Some((640, 480)), true, yuki, mins(14));
    let img_b = demo_file(2, "mk2-board-layout.png", 980_000, "image/png", FileKind::Image, Some((720, 405)), true, tomas, mins(14));
    let img_c = demo_file(3, "dashboard-metrics.png", 640_000, "image/png", FileKind::Image, Some((640, 480)), true, maya, mins(14));
    let code = demo_file(4, "thermal_control.rs", DEMO_RUST_CODE.len() as i64, "text/plain", FileKind::Text, None, false, tomas, mins(8));
    let video = demo_file(5, "enclosure-drop-test.mp4", 18_400_000, "video/mp4", FileKind::Video, None, false, tomas, mins(5));
    let audio = demo_file(6, "acoustic-sweep.m4a", 1_240_000, "audio/mp4", FileKind::Audio, None, false, yuki, mins(5));
    let pdf = demo_file(7, "mk2-thermal-spec.pdf", 2_310_000, "application/pdf", FileKind::Pdf, None, false, maya, mins(3));
    let script = demo_file(8, "flash-board.sh", 4_200, "text/x-shellscript", FileKind::Other, None, false, tomas, mins(2));

    if let Some(home) = &mut app.home {
        home.files.thumbs.seed_ready(img_a.id, demo_file_image(DemoFileArt::AlpineDusk));
        home.files.thumbs.seed_ready(img_b.id, demo_file_image(DemoFileArt::BoardLayout));
        home.files.thumbs.seed_ready(img_c.id, demo_file_image(DemoFileArt::InterfaceMock));
        home.files
            .texts
            .seed_ready(code.id, TextContent { text: DEMO_RUST_CODE.to_owned(), truncated: false, limit_bytes: MAX_SNIPPET_BYTES });
        home.files.durations.insert(video.id, 102);
        home.files.durations.insert(audio.id, 48);
        home.files.bump();
    }

    post_demo_message(app, 1_020, 1, yuki, "Here are the latest Mk2 renders and board layout shots:", 14, vec![img_a, img_b, img_c]);
    post_demo_message(app, 1_021, 2, tomas, "Updated the fan curve controller and ran the thermal bench capture:", 8, vec![code]);
    post_demo_message(
        app,
        1_022,
        3,
        tomas,
        "Drop test video, acoustic sweep, spec PDF, and the bench flash script:",
        4,
        vec![video, audio, pdf, script],
    );
    app.changed();
}

/// Message stream showing calm loading and failed thumbnail states, a loading code preview, and an
/// active streaming download with progress bar and Cancel button.
pub fn files_states_scene(app: &mut App) {
    let (maya, tomas, _) = demo_authors(app);
    let now = app.now;
    let mins = |m| now.saturating_sub(SignedDuration::from_mins(m)).unwrap_or(now);

    let loading_img =
        demo_file(10, "studio-prototype.jpg", 2_800_000, "image/jpeg", FileKind::Image, Some((450, 600)), true, maya, mins(6));
    let failed_img =
        demo_file(11, "chamber-thermal-map.png", 1_900_000, "image/png", FileKind::Image, Some((640, 480)), true, tomas, mins(5));
    let loading_code = demo_file(12, "boot_sequence.toml", 8_192, "text/plain", FileKind::Text, None, false, tomas, mins(3));
    let downloading_pdf =
        demo_file(13, "compliance-report-q4.pdf", 12_400_000, "application/pdf", FileKind::Pdf, None, false, maya, mins(2));

    if let Some(home) = &mut app.home {
        home.files.thumbs.seed_loading(loading_img.id);
        home.files.thumbs.seed_failed(failed_img.id);
        home.files.texts.seed_loading(loading_code.id);
        home.files.seed_download(downloading_pdf.id, 7_680_000, Some(12_400_000), false);
        home.files.bump();
    }

    post_demo_message(app, 1_030, 10, maya, "Uploading prototype shots from the lab:", 6, vec![loading_img, failed_img]);
    post_demo_message(
        app,
        1_031,
        11,
        tomas,
        "Config and Q4 compliance packet (download in progress):",
        2,
        vec![loading_code, downloading_pdf],
    );
    app.changed();
}

/// Full-window file viewer open on a full-resolution generated image with Previous/Next arrows,
/// top metadata bar, "Show in channel", Open, Download, and zoom controls.
pub fn file_viewer_image_scene(app: &mut App) {
    files_messages_scene(app);
    let (maya, tomas, yuki) = demo_authors(app);
    let now = app.now;
    let mins = |m| now.saturating_sub(SignedDuration::from_mins(m)).unwrap_or(now);
    let channel = app.home.as_ref().and_then(|h| h.channel()).map(|c| c.id).unwrap_or_else(ChannelId::new);

    let img_a =
        demo_file(1, "alpine-enclosure-render.png", 1_420_000, "image/png", FileKind::Image, Some((640, 480)), true, yuki, mins(14));
    let img_b = demo_file(2, "mk2-board-layout.png", 980_000, "image/png", FileKind::Image, Some((720, 405)), true, tomas, mins(14));
    let img_c = demo_file(3, "dashboard-metrics.png", 640_000, "image/png", FileKind::Image, Some((640, 480)), true, maya, mins(14));
    let origin = FileOrigin { channel, message: MessageId(demo_uuid(41, 1)), thread: None, seq: Some(EventSeq(1_020)) };

    if let Some(home) = &mut app.home {
        home.files.full_images.seed_ready(img_b.id, demo_file_image(DemoFileArt::BoardLayout));
        home.files.viewer = FileViewer::new(
            vec![
                ViewerItem { file: img_a, origin: Some(origin), duration_secs: None },
                ViewerItem { file: img_b, origin: Some(origin), duration_secs: None },
                ViewerItem { file: img_c, origin: Some(origin), duration_secs: None },
            ],
            1,
            None,
        );
        home.files.bump();
    }
}

/// Full-window file viewer open on a syntax-highlighted Rust source file with line numbers,
/// truncation notice, Copy, "Show in channel", and Download.
pub fn file_viewer_text_scene(app: &mut App) {
    files_messages_scene(app);
    let (_, tomas, yuki) = demo_authors(app);
    let now = app.now;
    let mins = |m| now.saturating_sub(SignedDuration::from_mins(m)).unwrap_or(now);
    let channel = app.home.as_ref().and_then(|h| h.channel()).map(|c| c.id).unwrap_or_else(ChannelId::new);

    let img_a =
        demo_file(1, "alpine-enclosure-render.png", 1_420_000, "image/png", FileKind::Image, Some((640, 480)), true, yuki, mins(14));
    let code = demo_file(4, "thermal_control.rs", 640_000, "text/plain", FileKind::Text, None, false, tomas, mins(8));
    let origin = FileOrigin { channel, message: MessageId(demo_uuid(41, 2)), thread: None, seq: Some(EventSeq(1_021)) };

    if let Some(home) = &mut app.home {
        home.files
            .texts
            .seed_ready(code.id, TextContent { text: DEMO_RUST_CODE.to_owned(), truncated: true, limit_bytes: MAX_VIEWER_TEXT_BYTES });
        home.files.viewer = FileViewer::new(
            vec![
                ViewerItem { file: img_a, origin: Some(origin), duration_secs: None },
                ViewerItem { file: code, origin: Some(origin), duration_secs: None },
            ],
            1,
            None,
        );
        home.files.bump();
    }
}

/// Full-page workspace File browser showing filters and a list of mixed file kinds, with their
/// channels and people, under each sort of date heading.
pub fn file_browser_scene(app: &mut App) {
    let (maya, tomas, yuki) = demo_authors(app);
    let now = app.now;
    let mins = |m| now.saturating_sub(SignedDuration::from_mins(m)).unwrap_or(now);
    let mut channels: Vec<(String, ChannelId)> = app
        .home
        .as_ref()
        .map(|h| h.store.channels().filter(|e| !e.channel.kind.is_direct()).map(|e| (e.channel.name.clone(), e.channel.id)).collect())
        .unwrap_or_default();
    channels.sort_by(|a, b| a.0.cmp(&b.0));
    let ch1 =
        channels.iter().find(|(n, _)| n == "launch-mk2").or_else(|| channels.first()).map(|(_, id)| *id).unwrap_or_else(ChannelId::new);
    let ch2 = channels.iter().find(|(n, _)| n == "firmware").or_else(|| channels.get(1)).map(|(_, id)| *id).unwrap_or(ch1);

    let f1 = demo_file(21, "alpine-enclosure-render.png", 1_420_000, "image/png", FileKind::Image, Some((640, 480)), true, yuki, mins(12));
    let f2 = demo_file(22, "thermal_control.rs", 14_800, "text/plain", FileKind::Text, None, false, tomas, mins(35));
    let f3 = demo_file(23, "enclosure-drop-test.mp4", 18_400_000, "video/mp4", FileKind::Video, None, false, tomas, mins(95));
    let f4 = demo_file(24, "mk2-thermal-spec.pdf", 2_310_000, "application/pdf", FileKind::Pdf, None, false, maya, mins(180));
    let f5 = demo_file(25, "acoustic-sweep.m4a", 1_240_000, "audio/mp4", FileKind::Audio, None, false, yuki, mins(260));
    let f6 = demo_file(26, "flash-board.sh", 4_200, "text/x-shellscript", FileKind::Other, None, false, tomas, mins(410));
    // The older files fall under the other date headings.
    let days = |d: i64| mins(d * 24 * 60);
    let png = |n, name, art_size, by, at| demo_file(n, name, 980_000, "image/png", FileKind::Image, Some(art_size), true, by, at);
    let office = |n, name, size, by, at| demo_file(n, name, size, "application/zip", FileKind::Other, None, false, by, at);
    let f7 = office(27, "mk2-bill-of-materials.xlsx", 10_400, maya, days(1));
    let f8 = png(28, "mk2-board-layout.png", (720, 405), tomas, days(1));
    let f9 = office(29, "launch-review.pptx", 4_800_000, yuki, days(3));
    let f10 = png(30, "dashboard-metrics.png", (640, 480), maya, days(4));
    let f11 = office(31, "supplier-terms.docx", 88_000, maya, days(40));
    let f12 = office(32, "field-logs.zip", 48_200_000, tomas, days(41));

    if let Some(home) = &mut app.home {
        home.files.thumbs.seed_ready(f1.id, demo_file_image(DemoFileArt::AlpineDusk));
        home.files.thumbs.seed_ready(f8.id, demo_file_image(DemoFileArt::BoardLayout));
        home.files.thumbs.seed_ready(f10.id, demo_file_image(DemoFileArt::InterfaceMock));
        home.files.bump();
    }

    let make_origin =
        |ch: ChannelId, n: u128| Some(FileOrigin { channel: ch, message: MessageId(demo_uuid(42, n)), thread: None, seq: None });
    app.file_browser.open = true;
    app.file_browser.loading = false;
    app.file_browser.items = vec![
        BrowserFile { file: f1, origin: make_origin(ch1, 1) },
        BrowserFile { file: f2, origin: make_origin(ch2, 2) },
        BrowserFile { file: f3, origin: make_origin(ch1, 3) },
        BrowserFile { file: f4, origin: make_origin(ch1, 4) },
        BrowserFile { file: f5, origin: make_origin(ch2, 5) },
        BrowserFile { file: f6, origin: make_origin(ch2, 6) },
        BrowserFile { file: f7, origin: make_origin(ch1, 7) },
        BrowserFile { file: f8, origin: make_origin(ch1, 8) },
        BrowserFile { file: f9, origin: make_origin(ch1, 9) },
        BrowserFile { file: f10, origin: make_origin(ch2, 10) },
        BrowserFile { file: f11, origin: make_origin(ch1, 11) },
        BrowserFile { file: f12, origin: make_origin(ch2, 12) },
    ];
    app.file_browser.next = Some(FileId(demo_uuid(40, 32)));
}

/// Workspace File browser with a file selected, so its actions show, and another one downloading.
pub fn file_browser_active_scene(app: &mut App) {
    file_browser_scene(app);
    app.file_browser.selected = Some(FileId(demo_uuid(40, 22)));
    if let Some(home) = &mut app.home {
        home.files.seed_download(FileId(demo_uuid(40, 23)), 7_680_000, Some(18_400_000), false);
    }
}

/// Workspace File browser as a grid of previews, with one file selected and another downloading.
pub fn file_browser_grid_scene(app: &mut App) {
    file_browser_scene(app);
    app.file_browser.layout = FileBrowserLayout::Grid;
    app.file_browser.selected = Some(FileId(demo_uuid(40, 24)));
    if let Some(home) = &mut app.home {
        home.files.seed_download(FileId(demo_uuid(40, 22)), 6_000, Some(14_800), false);
    }
}

/// Workspace File browser with the menu of actions open for one file, as the keyboard opens it.
pub fn file_browser_menu_scene(app: &mut App) {
    file_browser_scene(app);
    app.open_file_browser_item_menu(FileId(demo_uuid(40, 24)), None);
}

/// Workspace File browser showing the calm empty state with an active search filter.
pub fn file_browser_empty_scene(app: &mut App) {
    app.file_browser.open = true;
    app.file_browser.loading = false;
    app.file_browser.query = TextEdit::new("nonexistent-spec");
    app.file_browser.kind = Some(FileKind::Pdf);
    app.file_browser.items.clear();
    app.file_browser.next = None;
}
