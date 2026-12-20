//! Custom workspace emoji, aliases, image validation, permissions, events, and serving.

use std::io::Cursor;
use std::path::Path;

use image::codecs::gif::{GifEncoder, Repeat};
use image::{Delay, Frame, ImageFormat, Rgba, RgbaImage};
use rivet_core::admin::{ListAuditLog, UpdateWorkspaceSettings};
use rivet_core::emoji::{
    Add as AddEmoji, Alias as AliasEmoji, List as ListEmoji, MAX_ALIAS_DEPTH, MAX_GIF_FRAMES, MAX_IMAGE_BYTES, MAX_IMAGE_SIDE,
    Remove as RemoveEmoji, Rename as RenameEmoji,
};
use rivet_core::message::{Anchor, History, Post, React};
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{EmojiId, ErrorCode, Event, FileId};
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Person, serve, serve_temp};

/// Counts regular files stored anywhere under `root`.
fn count_files(root: &Path) -> usize {
    /// Recursively walks `dir`, adding every regular file to `total`.
    fn walk(dir: &Path, total: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, total);
            } else if path.is_file() {
                *total += 1;
            }
        }
    }
    let mut total = 0;
    walk(root, &mut total);
    total
}

/// Encodes a solid-color RGBA PNG of the given dimensions.
fn make_png(width: u32, height: u32, color: Rgba<u8>) -> Vec<u8> {
    let img = RgbaImage::from_pixel(width, height, color);
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
    out
}

/// Encodes an animated GIF with `frames` frames of the given dimensions.
fn make_gif(width: u32, height: u32, frames: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = GifEncoder::new_with_speed(&mut out, 30);
    encoder.set_repeat(Repeat::Infinite).unwrap();
    for i in 0..frames {
        let shade = u8::try_from((i * 41) % 255).unwrap_or(0);
        let buf = RgbaImage::from_pixel(width, height, Rgba([shade, 180, 90, 255]));
        encoder.encode_frame(Frame::from_parts(buf, 0, 0, Delay::from_numer_denom_ms(80, 1))).unwrap();
    }
    drop(encoder);
    out
}

/// Builds a valid-CRC PNG header claiming huge dimensions without allocating gigabytes.
fn make_png_bomb(width: u32, height: u32) -> Vec<u8> {
    /// Computes the IEEE CRC-32 checksum required at the end of every PNG chunk.
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }
    /// Appends one length-prefixed, CRC-checked PNG chunk to `out`.
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32(&out[start..]).to_be_bytes());
    }
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Covers adding, listing, booting, aliasing, renaming, removing with cascading aliases,
/// reactions keeping text after deletion, storage cleanup, serving headers, and workspace events.
#[sqlx::test]
async fn add_list_boot_alias_rename_remove_and_events(db: PgPool) {
    let (address, dir, _storage) = serve_temp(db.clone(), 16 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let general = ada.channel("general").await;

    let mut bob_gw = bob.listen().await;
    let mut gus_gw = gus.listen().await;

    // Upload a 256x128 PNG and add it as `:shipit:`; server scales it to 128x64.
    let upload = bob.upload("shipit.png", make_png(256, 128, Rgba([20, 180, 240, 255]))).await;
    let shipit = bob.call(AddEmoji { name: "shipit".into(), file: upload.id }).await.unwrap();
    assert_eq!(shipit.name, "shipit");
    assert_eq!(shipit.created_by, bob.member());
    let img = shipit.image().expect("picture emoji should carry image metadata");
    assert_eq!(img.media_type, "image/png");
    assert_eq!((img.width, img.height), (128, 64));
    assert!(!img.animated);
    assert!(img.size > 0 && usize::try_from(img.size).unwrap() <= MAX_IMAGE_BYTES);

    // Both regular members and guests receive `EmojiAdded`.
    assert_eq!(bob_gw.event().await.1, Event::EmojiAdded { emoji: shipit.clone() });
    assert_eq!(gus_gw.event().await.1, Event::EmojiAdded { emoji: shipit.clone() });

    // Serve the picture to both members and guests with safe headers and ETag caching.
    let res = gus.get_emoji(shipit.id, &[]).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers().get("content-type").unwrap(), "image/png");
    assert_eq!(res.headers().get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(res.headers().get("content-security-policy").unwrap(), "sandbox; default-src 'none'");
    assert!(res.headers().get("cache-control").unwrap().to_str().unwrap().contains("private"));
    assert!(res.headers().get("content-disposition").unwrap().to_str().unwrap().starts_with("inline;"));
    let etag = res.headers().get("etag").unwrap().to_str().unwrap().to_owned();
    let served_bytes = res.bytes().await.unwrap();
    let decoded = image::load_from_memory(&served_bytes).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (128, 64));
    assert_eq!(gus.get_emoji(shipit.id, &[("if-none-match", &etag)]).await.status(), 304);

    // Add an alias to a custom emoji, a chained alias, and an alias to a built-in emoji.
    let released = ada.call(AliasEmoji { name: "released".into(), target: "shipit".into() }).await.unwrap();
    assert_eq!(released.alias_target(), Some("shipit"));
    assert_eq!(bob_gw.event().await.1, Event::EmojiAdded { emoji: released.clone() });
    assert_eq!(gus_gw.event().await.1, Event::EmojiAdded { emoji: released.clone() });
    // Aliases have no image of their own on `/emoji/{id}`.
    assert_eq!(ada.get_emoji(released.id, &[]).await.status(), 404);

    let deploy = bob.call(AliasEmoji { name: "deploy".into(), target: "released".into() }).await.unwrap();
    assert_eq!(deploy.alias_target(), Some("released"));
    assert_eq!(bob_gw.event().await.1, Event::EmojiAdded { emoji: deploy.clone() });
    assert_eq!(gus_gw.event().await.1, Event::EmojiAdded { emoji: deploy.clone() });

    let yay = bob.call(AliasEmoji { name: "yay".into(), target: "tada".into() }).await.unwrap();
    assert_eq!(yay.alias_target(), Some("tada"));
    assert_eq!(bob_gw.event().await.1, Event::EmojiAdded { emoji: yay.clone() });
    assert_eq!(gus_gw.event().await.1, Event::EmojiAdded { emoji: yay.clone() });

    // `emoji.list` and `workspaces.boot` return all four emoji sorted by name (guests included).
    let listed = gus.call(ListEmoji {}).await.unwrap();
    let names: Vec<&str> = listed.emoji.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["deploy", "released", "shipit", "yay"]);
    let booted = gus.boot().await;
    let boot_names: Vec<&str> = booted.emoji.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(boot_names, ["deploy", "released", "shipit", "yay"]);

    // Rename `:shipit:` -> `:launch:`; dependent alias `:released:` updates its target and emits `EmojiUpdated`.
    let launch = bob.call(RenameEmoji { emoji: shipit.id, name: "launch".into() }).await.unwrap();
    assert_eq!(launch.name, "launch");
    assert_eq!(bob_gw.event().await.1, Event::EmojiUpdated { emoji: launch.clone() });
    let (_, dep_ev) = bob_gw.event().await;
    assert!(matches!(&dep_ev, Event::EmojiUpdated { emoji } if emoji.id == released.id && emoji.alias_target() == Some("launch")));
    assert_eq!(gus_gw.event().await.1, Event::EmojiUpdated { emoji: launch.clone() });
    assert_eq!(gus_gw.event().await.1, dep_ev);

    // Post a message and react with `:launch:` so we can confirm both keep the text after removal.
    let msg = bob.post(general, "Ready to :launch:!").await;
    bob.call(React { message: msg.id, emoji: "launch".into(), on: true }).await.unwrap();
    // Drain the message and reaction events on Bob's gateway.
    assert!(matches!(bob_gw.event().await.1, Event::MessagePosted { .. }));
    assert!(matches!(bob_gw.event().await.1, Event::ReactionUpdated { .. }));

    // Removing `:launch:` removes `:launch:`, `:released:` (even though Ada added it), and `:deploy:`
    // in one change, while keeping `:yay:` intact and deleting the stored emoji image bytes.
    let emoji_dir = dir.path().join("emoji");
    assert_eq!(count_files(&emoji_dir), 1, "one processed emoji picture should live under emoji/");
    bob.call(RemoveEmoji { emoji: launch.id }).await.unwrap();
    assert_eq!(bob_gw.event().await.1, Event::EmojiRemoved { emoji: launch.id, name: "launch".into() });
    assert_eq!(bob_gw.event().await.1, Event::EmojiRemoved { emoji: deploy.id, name: "deploy".into() });
    assert_eq!(bob_gw.event().await.1, Event::EmojiRemoved { emoji: released.id, name: "released".into() });
    assert_eq!(gus_gw.event().await.1, Event::EmojiRemoved { emoji: launch.id, name: "launch".into() });
    assert_eq!(gus_gw.event().await.1, Event::EmojiRemoved { emoji: deploy.id, name: "deploy".into() });
    assert_eq!(gus_gw.event().await.1, Event::EmojiRemoved { emoji: released.id, name: "released".into() });

    // Processed picture was purged from storage and `GET /emoji/{id}` now returns 404.
    assert_eq!(count_files(&emoji_dir), 0, "removed emoji bytes should be purged from storage");
    assert_eq!(ada.get_emoji(launch.id, &[]).await.status(), 404);
    let remaining: Vec<String> = ada.call(ListEmoji {}).await.unwrap().emoji.into_iter().map(|e| e.name).collect();
    assert_eq!(remaining, ["yay"]);

    // Old message text and reaction keep the emoji name intact.
    let history = ada.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 10 }).await.unwrap();
    let kept = history.messages.iter().find(|m| m.id == msg.id).unwrap();
    assert_eq!(kept.text, "Ready to :launch:!");
    assert_eq!(kept.reactions.len(), 1);
    assert_eq!(kept.reactions[0].emoji, "launch");

    // Audit log recorded add, alias, rename, and remove entries.
    let audit = ada.call(ListAuditLog::default()).await.unwrap();
    let actions: Vec<&str> = audit.entries.iter().map(|e| e.action.as_str()).collect();
    assert!(actions.contains(&"emoji.added"));
    assert!(actions.contains(&"emoji.renamed"));
    assert!(actions.contains(&"emoji.removed"));
}

/// Covers name validation, built-in shadowing, duplicates, alias limits, guest refusal,
/// workspace `add_emoji` settings, creator/admin removal rules, and cross-workspace isolation.
#[sqlx::test]
async fn validation_permissions_settings_and_workspace_isolation(db: PgPool) {
    let address = serve(db, rivet_server::bus::Bus::local()).await;
    let owner = Person::founder(&address, "Owner").await;
    let admin = owner.invite("Admin", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let carol = owner.invite("Carol", Role::Member).await;
    let guest = owner.invite("Guest", Role::Guest).await;
    let outsider = Person::founder(&address, "Eve").await;

    let bob_png = bob.upload("ok.png", make_png(32, 32, Rgba([100, 120, 200, 255]))).await;
    let guest_png = guest.upload("g.png", make_png(32, 32, Rgba([100, 120, 200, 255]))).await;
    let outsider_png = outsider.upload("e.png", make_png(32, 32, Rgba([100, 120, 200, 255]))).await;

    // Invalid names, skin tones, and built-in emoji names are refused.
    assert_eq!(bob.refused(AddEmoji { name: "BadName".into(), file: bob_png.id }).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(AddEmoji { name: "wave::skin-tone-3".into(), file: bob_png.id }).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(AddEmoji { name: ":parrot:".into(), file: bob_png.id }).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(AddEmoji { name: "tada".into(), file: bob_png.id }).await, ErrorCode::Conflict);
    assert_eq!(bob.refused(AliasEmoji { name: "+1".into(), target: "tada".into() }).await, ErrorCode::Conflict);
    assert_eq!(bob.refused(AliasEmoji { name: "same".into(), target: "same".into() }).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(AliasEmoji { name: "orphan".into(), target: "does_not_exist".into() }).await, ErrorCode::NotFound);

    // Guests can never add, alias, rename, or remove custom emoji.
    assert_eq!(guest.refused(AddEmoji { name: "guest_pic".into(), file: guest_png.id }).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(AliasEmoji { name: "guest_yay".into(), target: "tada".into() }).await, ErrorCode::Forbidden);

    // Bob adds `:bob_pic:`; duplicate name is refused.
    let bob_pic = bob.call(AddEmoji { name: "bob_pic".into(), file: bob_png.id }).await.unwrap();
    assert_eq!(carol.refused(AliasEmoji { name: "bob_pic".into(), target: "tada".into() }).await, ErrorCode::Conflict);

    // Carol (another regular member) and Guest cannot rename or remove Bob's emoji; Admin can.
    assert_eq!(carol.refused(RenameEmoji { emoji: bob_pic.id, name: "stolen".into() }).await, ErrorCode::Forbidden);
    assert_eq!(carol.refused(RemoveEmoji { emoji: bob_pic.id }).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(RenameEmoji { emoji: bob_pic.id, name: "stolen".into() }).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(RemoveEmoji { emoji: bob_pic.id }).await, ErrorCode::Forbidden);

    // Outsider in another workspace cannot see, fetch, rename, remove, or borrow files across workspaces.
    assert!(outsider.call(ListEmoji {}).await.unwrap().emoji.is_empty());
    assert!(outsider.boot().await.emoji.is_empty());
    assert_eq!(outsider.get_emoji(bob_pic.id, &[]).await.status(), 404);
    assert_eq!(outsider.refused(RenameEmoji { emoji: bob_pic.id, name: "other".into() }).await, ErrorCode::NotFound);
    assert_eq!(outsider.refused(RemoveEmoji { emoji: bob_pic.id }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(AddEmoji { name: "cross".into(), file: outsider_png.id }).await, ErrorCode::NotFound);

    // Restrict `add_emoji` to Admins: members are refused, admins and owners succeed.
    let updated_ws = owner.call(UpdateWorkspaceSettings { add_emoji: Some(WhoCan::Admins), ..Default::default() }).await.unwrap();
    assert_eq!(updated_ws.settings.add_emoji, WhoCan::Admins);
    assert_eq!(bob.refused(AddEmoji { name: "blocked".into(), file: bob_png.id }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(AliasEmoji { name: "blocked_alias".into(), target: "tada".into() }).await, ErrorCode::Forbidden);
    let admin_alias = admin.call(AliasEmoji { name: "admin_yay".into(), target: "tada".into() }).await.unwrap();
    assert_eq!(admin_alias.name, "admin_yay");

    // Restrict `add_emoji` to Owners: admins cannot set or bypass an owner-only policy.
    owner.call(UpdateWorkspaceSettings { add_emoji: Some(WhoCan::Owners), ..Default::default() }).await.unwrap();
    assert_eq!(
        admin.refused(UpdateWorkspaceSettings { add_emoji: Some(WhoCan::Members), ..Default::default() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(admin.refused(AliasEmoji { name: "no_admin".into(), target: "tada".into() }).await, ErrorCode::Forbidden);
    owner.call(AliasEmoji { name: "owner_yay".into(), target: "tada".into() }).await.unwrap();

    // Admin can still remove Bob's emoji even while `add_emoji` is Owners.
    admin.call(RemoveEmoji { emoji: bob_pic.id }).await.unwrap();

    // Alias chain depth is bounded at `MAX_ALIAS_DEPTH`.
    let mut prev = "tada".to_owned();
    for depth in 1..=MAX_ALIAS_DEPTH {
        let name = format!("chain_{depth}");
        owner.call(AliasEmoji { name: name.clone(), target: prev }).await.unwrap();
        prev = name;
    }
    assert_eq!(owner.refused(AliasEmoji { name: "chain_too_deep".into(), target: prev }).await, ErrorCode::Invalid);
}

/// Covers animated GIF bounds, fake/SVG/corrupt/bomb/oversized uploads, and clean storage on errors.
#[sqlx::test]
async fn image_formats_gif_limits_and_rejected_uploads(db: PgPool) {
    let (address, dir, _storage) = serve_temp(db, 16 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let emoji_dir = dir.path().join("emoji");

    // Fake PNG (plain text), SVG pretending to be PNG, corrupt PNG, and PNG bomb are all refused.
    let fake_txt = ada.upload("fake.png", b"hello world".to_vec()).await;
    let fake_svg = ada.upload("vec.png", b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec()).await;
    let corrupt = ada.upload("bad.png", b"\x89PNG\r\n\x1a\ngarbage".to_vec()).await;
    let bomb = ada.upload("bomb.png", make_png_bomb(20_000, 20_000)).await;
    let huge = ada.upload("huge.png", vec![0x89; 11 * 1024 * 1024]).await;
    let bobs_file = bob.upload("bobs.png", make_png(32, 32, Rgba([1, 2, 3, 255]))).await;

    for (name, file) in
        [("fake_txt", fake_txt.id), ("fake_svg", fake_svg.id), ("corrupt", corrupt.id), ("png_bomb", bomb.id), ("huge", huge.id)]
    {
        assert_eq!(ada.refused(AddEmoji { name: name.into(), file }).await, ErrorCode::Invalid, "{name} should be refused");
    }
    // Another member's unshared upload or a missing file ID returns NotFound.
    assert_eq!(ada.refused(AddEmoji { name: "steal".into(), file: bobs_file.id }).await, ErrorCode::NotFound);
    assert_eq!(ada.refused(AddEmoji { name: "no_such_file".into(), file: FileId::new() }).await, ErrorCode::NotFound);

    // A file already shared in a message cannot be reused as an emoji source.
    let shared = ada.upload("shared.png", make_png(32, 32, Rgba([10, 20, 30, 255]))).await;
    ada.call(Post {
        channel: general,
        text: String::new(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![shared.id],
        kind: Default::default(),
        blocks: Vec::new(),
    })
    .await
    .unwrap();
    assert_eq!(ada.refused(AddEmoji { name: "from_msg".into(), file: shared.id }).await, ErrorCode::Invalid);
    assert_eq!(count_files(&emoji_dir), 0, "refused emoji additions must leave no objects under emoji/");

    // Bounded animated GIF stays animated and resizes to <= 128x128.
    let gif_file = ada.upload("parrot.gif", make_gif(200, 100, 4)).await;
    let animated = ada.call(AddEmoji { name: "dancing_parrot".into(), file: gif_file.id }).await.unwrap();
    let img = animated.image().unwrap();
    assert_eq!(img.media_type, "image/gif");
    assert_eq!((img.width, img.height), (i32::try_from(MAX_IMAGE_SIDE).unwrap(), 64));
    assert!(img.animated);
    assert_eq!(ada.get_emoji(animated.id, &[]).await.headers().get("content-type").unwrap(), "image/gif");

    // Over-frame-limit animated GIF is flattened to its static first frame as PNG.
    let long_gif = ada.upload("long.gif", make_gif(48, 48, MAX_GIF_FRAMES + 4)).await;
    let flattened = ada.call(AddEmoji { name: "long_parrot".into(), file: long_gif.id }).await.unwrap();
    let flat_img = flattened.image().unwrap();
    assert_eq!(flat_img.media_type, "image/png");
    assert_eq!((flat_img.width, flat_img.height), (48, 48));
    assert!(!flat_img.animated);

    // Nonexistent emoji ID returns 404.
    assert_eq!(ada.get_emoji(EmojiId::new(), &[]).await.status(), 404);
}
