//! Uploading, sharing, downloading, thumbnailing, listing, renaming, deleting and sweeping files.

use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use image::codecs::jpeg::JpegEncoder;
use image::{ImageEncoder as _, ImageFormat, Rgb, RgbImage};
use rivet_core::channel::{Archive, Create as CreateChannel, Leave, Unarchive};
use rivet_core::file::{Delete as DeleteFile, FileKind, List as ListFiles, MAX_PER_MESSAGE, Rename as RenameFile};
use rivet_core::message::{Anchor, Delete as DeleteMessage, Edit as EditMessage, History, Post};
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, ErrorCode, Event, FileId};
use rivet_server::files::sweep_once;
use sqlx::PgPool;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use uuid::Uuid;

use crate::harness::{Person, serve_temp, server_pool};

/// Builds a [`Post`] carrying `files` with a fresh random nonce.
fn post_with_files(channel: ChannelId, text: &str, files: Vec<FileId>) -> Post {
    Post {
        channel,
        text: text.into(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files,
        kind: Default::default(),
        blocks: Vec::new(),
    }
}

/// Counts regular files left anywhere under `root`.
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

/// Encodes a solid-color PNG of the given dimensions.
fn make_png(width: u32, height: u32, color: Rgb<u8>) -> Vec<u8> {
    let image = RgbImage::from_pixel(width, height, color);
    let mut buf = Vec::new();
    image.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png).unwrap();
    buf
}

/// Builds a 1200x600 JPEG whose top-left quadrant is red and the rest blue, tagged with EXIF
/// Orientation=6 (Rotate 90° CW), so after rotation it is 600x1200 with red in the top-right.
fn make_rotated_jpeg() -> Vec<u8> {
    let mut img = RgbImage::from_pixel(1200, 600, Rgb([0, 0, 255]));
    for y in 0..300 {
        for x in 0..600 {
            img.put_pixel(x, y, Rgb([255, 0, 0]));
        }
    }
    // Minimal big-endian TIFF EXIF chunk with Orientation (0x0112) = 6 (Rotate 90° CW).
    let exif = vec![
        b'M', b'M', 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, // TIFF header
        0x00, 0x01, // 1 IFD entry
        0x01, 0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x06, 0x00, 0x00, // Orientation = 6
        0x00, 0x00, 0x00, 0x00, // next IFD = 0
    ];
    let mut buf = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, 90);
    encoder.set_exif_metadata(exif).unwrap();
    encoder.encode_image(&img).unwrap();
    buf
}

/// Builds a tiny valid-CRC PNG header claiming enormous dimensions to test decompression-bomb
/// limits without allocating gigabytes.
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
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Verifies upload, unshared privacy, sharing, channel-member access, ETag caching and revocation.
#[sqlx::test]
async fn upload_share_download_and_access_control(db: PgPool) {
    let (address, _dir, _storage) = serve_temp(db.clone(), 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&address, "Eve").await;

    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;

    // Upload a PNG: uploader can download before sharing, nobody else can.
    let png = make_png(32, 24, Rgb([10, 200, 80]));
    let file = ada.upload("diagram.png", png.clone()).await;
    assert_eq!(file.media_type, "image/png");
    assert_eq!(file.kind, FileKind::Image);
    assert_eq!((file.width, file.height, file.has_thumbnail), (Some(32), Some(24), true));

    let own = ada.get_file(file.id, false, &[]).await;
    assert_eq!(own.status(), 200);
    assert_eq!(own.bytes().await.unwrap().as_ref(), png.as_slice());
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 404);
    assert_eq!(outsider.get_file(file.id, false, &[]).await.status(), 404);

    // Share in a private channel, with no text.
    let message = ada.call(post_with_files(secret, "", vec![file.id])).await.unwrap();
    assert!(message.text.is_empty());
    assert_eq!(message.files.len(), 1);
    assert_eq!(message.files[0].id, file.id);

    // Non-member, guest and another workspace are all refused with 404.
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 404);
    assert_eq!(bob.get_file(file.id, true, &[]).await.status(), 404);
    assert_eq!(guest.get_file(file.id, false, &[]).await.status(), 404);
    assert_eq!(outsider.get_file(file.id, false, &[]).await.status(), 404);

    // Put Bob into the private channel (directly via DB, since channel invites are a separate
    // feature), verify he can download, then have him leave and verify access is revoked.
    sqlx::query("insert into channel_members (channel_id, member_id) values ($1, $2)")
        .bind(secret)
        .bind(bob.member())
        .execute(&db)
        .await
        .unwrap();
    let res = bob.get_file(file.id, false, &[]).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers().get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(res.headers().get("content-security-policy").unwrap(), "sandbox; default-src 'none'");
    assert!(res.headers().get("cache-control").unwrap().to_str().unwrap().contains("private"));
    assert!(res.headers().get("content-disposition").unwrap().to_str().unwrap().starts_with("inline;"));
    let etag = res.headers().get("etag").unwrap().to_str().unwrap().to_owned();
    assert_eq!(res.bytes().await.unwrap().as_ref(), png.as_slice());

    // ETag conditional request returns 304 Not Modified.
    let cached = bob.get_file(file.id, false, &[("if-none-match", &etag)]).await;
    assert_eq!(cached.status(), 304);

    // Once Bob leaves the private channel, he can no longer download the file.
    bob.call(Leave { channel: secret }).await.unwrap();
    assert_eq!(bob.get_file(file.id, false, &[]).await.status(), 404);

    // Share another file in #general (public): Bob (member) can read, guest outside #general cannot.
    let pub_file = ada.upload("notes.txt", b"hello public".to_vec()).await;
    ada.call(post_with_files(general, "see attached", vec![pub_file.id])).await.unwrap();
    assert_eq!(bob.get_file(pub_file.id, false, &[]).await.status(), 200);
    assert_eq!(guest.get_file(pub_file.id, false, &[]).await.status(), 404);
}

/// Verifies sniffed HTML/SVG are forced as attachments, PDF is inline, and tricky names can't
/// inject HTTP headers.
#[sqlx::test]
async fn lying_content_type_and_tricky_names(db: PgPool) {
    let (address, _dir, _storage) = serve_temp(db, 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    // HTML pretending to be a PNG is sniffed as HTML and forced to download as an attachment.
    let html = b"<!DOCTYPE html><html><script>alert(1)</script></html>".to_vec();
    let fake_png = ada.upload("evil.png", html.clone()).await;
    assert_eq!(fake_png.media_type, "text/html");
    assert_eq!(fake_png.kind, FileKind::Text);
    assert!(!fake_png.has_thumbnail);

    let res = ada.get_file(fake_png.id, false, &[]).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers().get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(res.headers().get("content-security-policy").unwrap(), "sandbox; default-src 'none'");
    let disp = res.headers().get("content-disposition").unwrap().to_str().unwrap().to_owned();
    assert!(disp.starts_with("attachment;"), "HTML must never be served inline: {disp}");
    assert_eq!(res.bytes().await.unwrap().as_ref(), html.as_slice());

    // SVG pretending to be a PNG is also forced to download as an attachment.
    let svg = b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec();
    let fake_svg = ada.upload("vector.png", svg).await;
    assert_ne!(fake_svg.kind, FileKind::Image);
    let disp = ada.get_file(fake_svg.id, false, &[]).await.headers().get("content-disposition").unwrap().to_str().unwrap().to_owned();
    assert!(disp.starts_with("attachment;"), "SVG must never be served inline: {disp}");

    // PDF is allowed inline, with sandbox CSP and nosniff.
    let pdf = b"%PDF-1.7\n1 0 obj<<>>endobj\n%%EOF\n".to_vec();
    let doc = ada.upload("spec.pdf", pdf).await;
    assert_eq!(doc.kind, FileKind::Pdf);
    let disp = ada.get_file(doc.id, false, &[]).await.headers().get("content-disposition").unwrap().to_str().unwrap().to_owned();
    assert!(disp.starts_with("inline;"), "PDF should be inline: {disp}");

    // Name with quotes, newlines and emoji: no header injection, UTF-8 name preserved in filename*.
    let tricky = ada.upload("report \"q1\"\r\nX-Injected: yes 🎉.txt", b"safe body".to_vec()).await;
    assert!(!tricky.name.contains('\r') && !tricky.name.contains('\n'));
    assert!(tricky.name.contains('"') && tricky.name.contains('🎉'));
    ada.call(post_with_files(general, "", vec![tricky.id])).await.unwrap();

    let res = ada.get_file(tricky.id, false, &[]).await;
    assert_eq!(res.status(), 200);
    assert!(res.headers().get("x-injected").is_none());
    let disp = res.headers().get("content-disposition").unwrap().to_str().unwrap();
    assert!(disp.starts_with("attachment; "));
    assert!(disp.contains("%22q1%22"));
    assert!(disp.contains("%F0%9F%8E%89"));
}

/// Verifies bounded, suffix, open-ended and out-of-bounds `Range` requests.
#[sqlx::test]
async fn range_requests_for_seeking(db: PgPool) {
    let (address, _dir, _storage) = serve_temp(db, 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let payload: Vec<u8> = (0u8..100).collect();
    let file = ada.upload("clip.bin", payload.clone()).await;

    let partial = ada.get_file(file.id, false, &[("range", "bytes=10-19")]).await;
    assert_eq!(partial.status(), 206);
    assert_eq!(partial.headers().get("content-range").unwrap(), "bytes 10-19/100");
    assert_eq!(partial.headers().get("content-length").unwrap(), "10");
    assert_eq!(partial.bytes().await.unwrap().as_ref(), &payload[10..20]);

    let suffix = ada.get_file(file.id, false, &[("range", "bytes=-5")]).await;
    assert_eq!(suffix.status(), 206);
    assert_eq!(suffix.headers().get("content-range").unwrap(), "bytes 95-99/100");
    assert_eq!(suffix.bytes().await.unwrap().as_ref(), &payload[95..100]);

    let open = ada.get_file(file.id, false, &[("range", "bytes=90-")]).await;
    assert_eq!(open.status(), 206);
    assert_eq!(open.headers().get("content-range").unwrap(), "bytes 90-99/100");
    assert_eq!(open.bytes().await.unwrap().as_ref(), &payload[90..100]);

    let oob = ada.get_file(file.id, false, &[("range", "bytes=200-300")]).await;
    assert_eq!(oob.status(), 416);
    assert_eq!(oob.headers().get("content-range").unwrap(), "bytes */100");
}

/// Verifies over-limit and interrupted uploads leave zero files in storage.
#[sqlx::test]
async fn oversize_and_interrupted_uploads_leave_nothing_behind(db: PgPool) {
    let (address, dir, _storage) = serve_temp(db, 1024).await;
    let ada = Person::founder(&address, "Ada").await;

    let too_big = ada.upload_raw("huge.bin", vec![0xAB; 2048]).await;
    assert_eq!(too_big.status(), 400);
    let err: ApiError = too_big.json().await.unwrap();
    assert_eq!(err.code, ErrorCode::Invalid);
    assert_eq!(count_files(dir.path()), 0, "rejected upload must leave no bytes behind");

    // A stream that errors mid-flight also leaves no bytes behind.
    let failing_stream = futures_util::stream::iter(vec![
        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"first chunk")),
        Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "disconnected")),
    ]);
    let broken = ada
        .http
        .post(format!("http://{address}/files?name=broken.bin"))
        .bearer_auth(ada.token.as_ref().unwrap().expose())
        .header(rivet_core::method::WORKSPACE_HEADER, ada.workspace.as_ref().unwrap().workspace.id.to_string())
        .body(reqwest::Body::wrap_stream(failing_stream))
        .send()
        .await;
    assert!(broken.is_err() || !broken.unwrap().status().is_success());
    // Give the server a brief moment to run drop/abort cleanup if it raced with client error.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(count_files(dir.path()), 0, "interrupted upload must leave no bytes behind");
}

/// Verifies >5 MiB multipart uploads succeed and mid-multipart oversize aborts leave no staging files.
#[sqlx::test]
async fn multipart_streaming_uploads_and_aborts_cleanly(db: PgPool) {
    // 5.5 MiB limit crosses the 5 MiB multipart threshold, while 6 MiB exceeds it mid-multipart.
    let (address, dir, _storage) = serve_temp(db, 5 * 1024 * 1024 + 512 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;

    let big = vec![0x42u8; 5 * 1024 * 1024 + 64 * 1024];
    let uploaded = ada.upload("large.bin", big.clone()).await;
    assert_eq!(uploaded.size, big.len() as i64);
    let fetched = ada.get_file(uploaded.id, false, &[]).await.bytes().await.unwrap();
    assert_eq!(fetched.len(), big.len());
    assert!(fetched.iter().all(|&b| b == 0x42));
    assert_eq!(count_files(dir.path()), 1);

    // Oversize after multipart has already started writing staging data must leave no extra files.
    let too_big = ada.upload_raw("too-large.bin", vec![0x55u8; 6 * 1024 * 1024]).await;
    assert_eq!(too_big.status(), 400);
    assert_eq!(count_files(dir.path()), 1, "aborted multipart upload must leave no temp files behind");
}

/// Verifies file ownership, count limits, duplicate checks, idempotent nonce retries and caption edits.
#[sqlx::test]
async fn attachment_rules_and_nonce_retries(db: PgPool) {
    let (address, _dir, _storage) = serve_temp(db, 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;

    let adas_file = ada.upload("a.txt", b"ada".to_vec()).await;
    let bobs_file = bob.upload("b.txt", b"bob".to_vec()).await;

    // Cannot attach someone else's file or a nonexistent file.
    assert_eq!(ada.refused(post_with_files(general, "steal", vec![bobs_file.id])).await, ErrorCode::NotFound);
    assert_eq!(ada.refused(post_with_files(general, "ghost", vec![FileId::new()])).await, ErrorCode::NotFound);

    // Cannot attach the same file twice in one post, nor more than MAX_PER_MESSAGE files.
    assert_eq!(ada.refused(post_with_files(general, "dup", vec![adas_file.id, adas_file.id])).await, ErrorCode::Invalid);
    let mut too_many = Vec::new();
    for i in 0..=MAX_PER_MESSAGE {
        too_many.push(ada.upload(&format!("f{i}.txt"), b"x".to_vec()).await.id);
    }
    assert_eq!(ada.refused(post_with_files(general, "", too_many)).await, ErrorCode::Invalid);

    // Retrying the same nonce with the same file succeeds idempotently without attaching twice.
    let retryable = Post {
        channel: general,
        text: String::new(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![adas_file.id],
        kind: Default::default(),
        blocks: Vec::new(),
    };
    let sends = (0..4).map(|_| ada.call(retryable.clone()));
    let results = futures_util::future::join_all(sends).await;
    let first = results[0].as_ref().unwrap();
    assert_eq!(first.files.len(), 1);
    for result in &results {
        let msg = result.as_ref().unwrap();
        assert_eq!(msg.id, first.id);
        assert_eq!(msg.files.len(), 1);
    }

    // Attaching an already-shared file under a new nonce is refused.
    assert_eq!(ada.refused(post_with_files(general, "again", vec![adas_file.id])).await, ErrorCode::Conflict);

    // Editing a message with files to empty text is allowed.
    let edited = ada.call(EditMessage { message: first.id, text: "caption".into(), blocks: None }).await.unwrap();
    assert_eq!(edited.text, "caption");
    let cleared = ada.call(EditMessage { message: first.id, text: String::new(), blocks: None }).await.unwrap();
    assert!(cleared.text.is_empty());
    assert_eq!(cleared.files.len(), 1);
}

/// Verifies EXIF rotation, 720 px scaling, decompression-bomb rejection and corrupt-image fallback.
#[sqlx::test]
async fn thumbnails_respect_size_rotation_and_resist_bombs(db: PgPool) {
    let (address, _dir, _storage) = serve_temp(db, 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;

    // 1200x600 JPEG with EXIF Orientation=6 becomes 600x1200, thumbnailed to 360x720.
    let rotated = ada.upload("portrait.jpg", make_rotated_jpeg()).await;
    assert_eq!(rotated.media_type, "image/jpeg");
    assert_eq!(rotated.kind, FileKind::Image);
    assert_eq!((rotated.width, rotated.height, rotated.has_thumbnail), (Some(600), Some(1200), true));

    let thumb_res = ada.get_file(rotated.id, true, &[]).await;
    assert_eq!(thumb_res.status(), 200);
    assert_eq!(thumb_res.headers().get("content-type").unwrap(), "image/jpeg");
    let thumb_bytes = thumb_res.bytes().await.unwrap();
    let decoded = image::load_from_memory(&thumb_bytes).unwrap().to_rgb8();
    assert_eq!(decoded.dimensions(), (360, 720));
    let top_right = decoded.get_pixel(340, 20);
    let top_left = decoded.get_pixel(20, 20);
    assert!(top_right[0] > 200 && top_right[2] < 60, "red quadrant should rotate to top-right: {top_right:?}");
    assert!(top_left[2] > 200 && top_left[0] < 60, "blue quadrant should be top-left: {top_left:?}");

    // Decompression bombs: one past the dimension limit, one past the decoded-byte limit.
    for (name, w, h) in [("wide-bomb.png", 20_000, 20_000), ("mem-bomb.png", 10_000, 10_000)] {
        let bomb = ada.upload(name, make_png_bomb(w, h)).await;
        assert_eq!(bomb.kind, FileKind::Image);
        assert_eq!((bomb.width, bomb.height, bomb.has_thumbnail), (None, None, false));
        assert_eq!(ada.get_file(bomb.id, true, &[]).await.status(), 404);
    }

    // A broken PNG is still stored as a file, just without a thumbnail.
    let broken = ada.upload("corrupt.png", b"\x89PNG\r\n\x1a\ngarbage".to_vec()).await;
    assert_eq!(broken.kind, FileKind::Image);
    assert!(!broken.has_thumbnail);
    assert_eq!(ada.get_file(broken.id, true, &[]).await.status(), 404);
}

/// Verifies `files.list` filtering/visibility, `files.rename`, `files.delete` and message deletion.
#[sqlx::test]
async fn list_rename_and_delete_propagate_events_and_remove_bytes(db: PgPool) {
    let (address, dir, _storage) = serve_temp(db, 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let mut bobs_gw = bob.listen().await;

    let img = ada.upload("photo.png", make_png(20, 20, Rgb([255, 100, 0]))).await;
    let doc = bob.upload("report.pdf", b"%PDF-1.7\n%%EOF\n".to_vec()).await;
    let secret_file = ada.upload("hush.txt", b"top secret".to_vec()).await;
    let _unshared = ada.upload("draft.txt", b"not posted".to_vec()).await;

    let msg_img = ada.call(post_with_files(general, "pic", vec![img.id])).await.unwrap();
    let msg_doc = bob.call(post_with_files(general, "pdf", vec![doc.id])).await.unwrap();
    ada.call(post_with_files(secret, "shh", vec![secret_file.id])).await.unwrap();

    // Drain the two MessagePosted events Bob receives in #general.
    assert_eq!(bobs_gw.message().await.id, msg_img.id);
    assert_eq!(bobs_gw.message().await.id, msg_doc.id);

    // Listing respects visibility and filters.
    let bobs_all = bob.call(ListFiles::default()).await.unwrap().files;
    assert_eq!(bobs_all.iter().map(|f| f.id).collect::<Vec<_>>(), [doc.id, img.id]);
    assert!(guest.call(ListFiles::default()).await.unwrap().files.is_empty());
    assert_eq!(bob.refused(ListFiles { channel: Some(secret), ..Default::default() }).await, ErrorCode::NotFound);

    let only_pdfs = ada.call(ListFiles { kind: Some(FileKind::Pdf), ..Default::default() }).await.unwrap().files;
    assert_eq!(only_pdfs.iter().map(|f| f.id).collect::<Vec<_>>(), [doc.id]);
    let from_ada = ada.call(ListFiles { channel: Some(general), from: Some(ada.member()), ..Default::default() }).await.unwrap().files;
    assert_eq!(from_ada.iter().map(|f| f.id).collect::<Vec<_>>(), [img.id]);
    let after_doc = bob.call(ListFiles { after: Some(doc.id), ..Default::default() }).await.unwrap().files;
    assert_eq!(after_doc.iter().map(|f| f.id).collect::<Vec<_>>(), [img.id]);

    // Only uploader or admin can rename; renaming updates the message via an event.
    assert_eq!(bob.refused(RenameFile { file: img.id, name: "stolen.png".into() }).await, ErrorCode::Forbidden);
    let etag_before = bob.get_file(img.id, false, &[]).await.headers().get("etag").unwrap().to_str().unwrap().to_owned();
    let renamed = ada.call(RenameFile { file: img.id, name: "sunset.png".into() }).await.unwrap();
    assert_eq!(renamed.name, "sunset.png");
    let (_, event) = bobs_gw.event().await;
    assert!(matches!(event, Event::MessageUpdated { message } if message.id == msg_img.id && message.files[0].name == "sunset.png"));
    let etag_after = bob.get_file(img.id, false, &[]).await.headers().get("etag").unwrap().to_str().unwrap().to_owned();
    assert_ne!(etag_before, etag_after);

    // Deleting a file removes its bytes (and thumbnail!) and updates its message via an event.
    assert_eq!(bob.refused(DeleteFile { file: img.id }).await, ErrorCode::Forbidden);
    let before_count = count_files(dir.path());
    ada.call(DeleteFile { file: img.id }).await.unwrap();
    let (_, event) = bobs_gw.event().await;
    assert!(matches!(event, Event::MessageUpdated { message } if message.id == msg_img.id && message.files.is_empty()));
    assert_eq!(count_files(dir.path()), before_count - 2, "image blob and its thumbnail should both be removed");
    assert_eq!(ada.get_file(img.id, false, &[]).await.status(), 404);

    // Deleting a message deletes its attached files and their bytes.
    let before_msg_del = count_files(dir.path());
    ada.call(DeleteMessage { message: msg_doc.id }).await.unwrap();
    let (_, event) = bobs_gw.event().await;
    assert!(matches!(event, Event::MessageUpdated { message } if message.id == msg_doc.id && message.deleted && message.files.is_empty()));
    assert_eq!(count_files(dir.path()), before_msg_del - 1);
    assert_eq!(bob.get_file(doc.id, false, &[]).await.status(), 404);

    // History agrees.
    let history = ada.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 10 }).await.unwrap().messages;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, msg_img.id);
    assert!(history[0].files.is_empty());
}

/// Verifies a file in an archived channel can be read but not renamed or deleted, until it's unarchived.
#[sqlx::test]
async fn files_in_an_archived_channel_stay_as_they_are(db: PgPool) {
    let (address, _dir, _storage) = serve_temp(db, 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let project = ada.call(CreateChannel { name: "project".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let file = ada.upload("plan.txt", b"the plan".to_vec()).await.id;
    ada.call(post_with_files(project, "plan", vec![file])).await.unwrap();

    ada.call(Archive { channel: project }).await.unwrap();
    assert_eq!(ada.get_file(file, false, &[]).await.status(), 200);
    assert_eq!(ada.refused(RenameFile { file, name: "old.txt".into() }).await, ErrorCode::Forbidden);
    assert_eq!(ada.refused(DeleteFile { file }).await, ErrorCode::Forbidden);

    ada.call(Unarchive { channel: project }).await.unwrap();
    ada.call(RenameFile { file, name: "old.txt".into() }).await.unwrap();
    ada.call(DeleteFile { file }).await.unwrap();
}

/// Verifies concurrent sweeps expire stale unshared uploads and clear queued deletions safely.
#[sqlx::test]
async fn sweep_removes_old_unshared_uploads_and_pending_deletions(db: PgPool) {
    let (address, dir, storage) = serve_temp(db.clone(), 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    let stale = ada.upload("old.png", make_png(16, 16, Rgb([1, 2, 3]))).await;
    let fresh = ada.upload("new.txt", b"keep me".to_vec()).await;
    let shared = ada.upload("shared.txt", b"posted".to_vec()).await;
    ada.call(post_with_files(general, "here", vec![shared.id])).await.unwrap();

    // Age `stale` past a day, and age `shared` past a day too (shared must NOT be swept).
    sqlx::query("update files set created_at = now() - interval '2 days' where id = any($1)")
        .bind(&[stale.id, shared.id][..])
        .execute(&db)
        .await
        .unwrap();

    // Simulate a previously failed deletion waiting in `storage_deletions`.
    let orphan_key = rivet_server::storage::Storage::new_key("blobs");
    storage.put(&orphan_key, axum::body::Bytes::from_static(b"leftover")).await.unwrap();
    sqlx::query("insert into storage_deletions (storage_key) values ($1)").bind(&orphan_key).execute(&db).await.unwrap();

    // Two concurrent sweeps should succeed cleanly, removing stale blob + stale thumb + orphan.
    let (a, b) = tokio::join!(
        sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)),
        sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.expired_files + b.expired_files, 1);
    assert_eq!(a.removed_objects + b.removed_objects, 3);

    // Stale and orphan are gone; fresh unshared and shared files remain readable.
    assert_eq!(ada.get_file(stale.id, false, &[]).await.status(), 404);
    assert_eq!(ada.get_file(fresh.id, false, &[]).await.status(), 200);
    assert_eq!(ada.get_file(shared.id, false, &[]).await.status(), 200);
    assert!(storage.get_bytes(&orphan_key).await.unwrap().is_none());
    assert_eq!(count_files(dir.path()), 2, "only fresh and shared blobs should remain on disk");
}

/// Verifies deleting a channel cascades its files through the trigger so the sweep removes their bytes.
#[sqlx::test]
async fn cascade_channel_delete_queues_bytes_for_sweep(db: PgPool) {
    let (address, dir, storage) = serve_temp(db.clone(), 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let doomed = ada.call(CreateChannel { name: "doomed".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let img = ada.upload("pic.png", make_png(24, 24, Rgb([10, 20, 30]))).await;
    ada.call(post_with_files(doomed, "bye", vec![img.id])).await.unwrap();
    assert_eq!(count_files(dir.path()), 2, "blob and thumbnail should exist on disk");

    sqlx::query("delete from channels where id = $1").bind(doomed).execute(&db).await.unwrap();
    let report = sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)).await.unwrap();
    assert_eq!(report.removed_objects, 2);
    assert_eq!(count_files(dir.path()), 0, "cascaded file blob and thumbnail must be swept");
}

/// Verifies a thumbnail finishing after the upload wait logs `MessageUpdated` once the file is shared.
#[sqlx::test]
async fn late_thumbnail_updates_shared_message_over_gateway(db: PgPool) {
    let dir = tempfile::tempdir().unwrap();
    let storage = rivet_server::storage::Storage::local(dir.path()).unwrap();
    let options = rivet_server::app::AppOptions { storage, ..Default::default() };
    let mut app = rivet_server::App::with_options(server_pool(&db), rivet_server::bus::Bus::local(), options);
    app.thumbnail_wait = Duration::from_millis(20);
    let slots = app.thumbnail_slots.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app.router()).await.unwrap() });

    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let mut bobs_gw = bob.listen().await;

    // Hold all thumbnail permits so the upload times out waiting for its thumbnail.
    let permits = slots.acquire_many(rivet_server::files::MAX_THUMBNAIL_JOBS as u32).await.unwrap();
    let uploaded = ada.upload("slow.png", make_png(40, 30, Rgb([200, 50, 50]))).await;
    assert!(!uploaded.has_thumbnail);

    // Share the file while its thumbnail is still pending.
    let posted = ada.call(post_with_files(general, "coming soon", vec![uploaded.id])).await.unwrap();
    assert!(!posted.files[0].has_thumbnail);
    assert_eq!(bobs_gw.message().await.id, posted.id);

    // Release the permits: thumbnail finishes and notifies the channel with MessageUpdated.
    drop(permits);
    let (_, event) = bobs_gw.event().await;
    match event {
        Event::MessageUpdated { message } => {
            assert_eq!(message.id, posted.id);
            assert_eq!(message.files.len(), 1);
            assert!(message.files[0].has_thumbnail);
            assert_eq!((message.files[0].width, message.files[0].height), (Some(40), Some(30)));
        }
        other => panic!("expected MessageUpdated for late thumbnail, got {other:?}"),
    }
    assert_eq!(bob.get_file(uploaded.id, true, &[]).await.status(), 200);
}

/// A thumbnail that finishes after its channel was archived is thrown away, and nobody is told.
#[sqlx::test]
async fn late_thumbnail_leaves_an_archived_channel_alone(db: PgPool) {
    let dir = tempfile::tempdir().unwrap();
    let storage = rivet_server::storage::Storage::local(dir.path()).unwrap();
    let options = rivet_server::app::AppOptions { storage: storage.clone(), ..Default::default() };
    let mut app = rivet_server::App::with_options(server_pool(&db), rivet_server::bus::Bus::local(), options);
    app.thumbnail_wait = Duration::from_millis(20);
    let slots = app.thumbnail_slots.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app.router()).await.unwrap() });

    let ada = Person::founder(&address, "Ada").await;
    let project = ada.call(CreateChannel { name: "project".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    // Hold all thumbnail permits, so that the thumbnail is made only after the channel is archived.
    let all = rivet_server::files::MAX_THUMBNAIL_JOBS as u32;
    let permits = slots.acquire_many(all).await.unwrap();
    let image = ada.upload("slow.png", make_png(40, 30, Rgb([200, 50, 50]))).await;
    ada.call(post_with_files(project, "coming soon", vec![image.id])).await.unwrap();
    ada.call(Archive { channel: project }).await.unwrap();
    let mut adas_gw = ada.listen().await;

    drop(permits);
    // The thumbnail asked for a permit first, so all of them are free again only once it's done.
    let _done = slots.acquire_many(all).await.unwrap();

    adas_gw.assert_quiet().await;
    assert_eq!(ada.get_file(image.id, true, &[]).await.status(), 404);
    let report = sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)).await.unwrap();
    assert_eq!(report.removed_objects, 1, "the unused thumbnail must be swept");
    assert_eq!(count_files(dir.path()), 1, "only the image itself should remain");
}

/// How many storage keys wait for the sweep, whether or not they're due.
async fn waiting_keys(db: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from storage_deletions").fetch_one(db).await.unwrap()
}

/// The key of an upload is on record while its bytes arrive, so a server that stops halfway leaves
/// nothing behind. Saving the file takes it off the record.
#[sqlx::test]
async fn an_upload_is_on_record_until_its_file_is_saved(db: PgPool) {
    let (address, dir, storage) = serve_temp(db.clone(), 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;

    // Written by hand, because the test must stop in the middle of the body.
    let mut socket = TcpStream::connect(&address).await.unwrap();
    let head = format!(
        "POST /files?name=slow.txt HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {}\r\n{WORKSPACE_HEADER}: {}\r\n\
         content-length: 10\r\nconnection: close\r\n\r\nhello",
        ada.token.as_ref().unwrap().expose(),
        ada.workspace.as_ref().unwrap().workspace.id,
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while waiting_keys(&db).await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the upload should be on record before its bytes have arrived");

    socket.write_all(b"world").await.unwrap();
    let mut answer = String::new();
    socket.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert_eq!(waiting_keys(&db).await, 0);

    // With nothing on record, a sweep leaves the new file alone.
    let report = sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)).await.unwrap();
    assert_eq!(report.removed_objects, 0);
    assert_eq!(count_files(dir.path()), 1);
}

/// Bytes whose row couldn't be saved stay on record, and the next sweep removes them.
#[sqlx::test]
async fn a_sweep_removes_the_bytes_of_an_upload_that_failed(db: PgPool) {
    let (address, dir, storage) = serve_temp(db.clone(), 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;

    sqlx::query("alter table files add constraint refuse_all check (false)").execute(&db).await.unwrap();
    assert_eq!(ada.upload_raw("lost.txt", b"lost".to_vec()).await.status(), 500);
    assert_eq!(count_files(dir.path()), 1, "the bytes were stored before the row failed");

    let report = sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)).await.unwrap();
    assert_eq!(report.removed_objects, 1);
    assert_eq!(count_files(dir.path()), 0);
    assert_eq!(waiting_keys(&db).await, 0);
}

/// Verifies database failures inside channel access propagate as 500 instead of 404.
#[sqlx::test]
async fn database_error_during_channel_access_is_not_masked_as_not_found(db: PgPool) {
    let (address, _dir, _storage) = serve_temp(db.clone(), 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let file = ada.upload("readme.txt", b"hello".to_vec()).await;
    ada.call(post_with_files(general, "hi", vec![file.id])).await.unwrap();

    // Take away a table that only the file access query reads, so that query fails and sign-in doesn't.
    sqlx::query("alter table message_block_files rename to message_block_files_gone").execute(&db).await.unwrap();
    let response = ada.get_file(file.id, false, &[]).await;
    assert_eq!(response.status(), 500);
    let err: ApiError = response.json().await.unwrap();
    assert_eq!(err.code, ErrorCode::Internal);
}

/// Verifies `files.list` query filtering (case-insensitive, SQL wildcards escaped), combined
/// filters, `shares` metadata, and strict channel/guest access isolation.
#[sqlx::test]
async fn list_query_and_shares_respect_channel_access_and_escape_wildcards(db: PgPool) {
    let (address, _dir, _storage) = serve_temp(db, 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;

    let report = ada.upload("Q1_100%_report.pdf", b"%PDF-1.7\n%%EOF\n".to_vec()).await;
    let notes = bob.upload("Q1-notes.txt", b"launch notes".to_vec()).await;
    let secret_report = ada.upload("Q1_100%_secret.pdf", b"%PDF-1.7\n%%EOF\n".to_vec()).await;

    let msg_report = ada.call(post_with_files(general, "report", vec![report.id])).await.unwrap();
    let msg_notes = bob.call(post_with_files(general, "notes", vec![notes.id])).await.unwrap();
    ada.call(post_with_files(secret, "secret", vec![secret_report.id])).await.unwrap();

    // Case-insensitive match finds both general files for Bob, never the private channel's file.
    let q1 = bob.call(ListFiles { query: Some("q1".into()), ..Default::default() }).await.unwrap();
    assert_eq!(q1.files.iter().map(|f| f.id).collect::<Vec<_>>(), [notes.id, report.id]);
    assert_eq!(q1.shares.len(), 2);
    assert!(
        q1.shares
            .iter()
            .any(|s| s.file == report.id && s.channel == general && s.message == msg_report.id && s.seq == Some(msg_report.seq))
    );
    assert!(
        q1.shares.iter().any(|s| s.file == notes.id && s.channel == general && s.message == msg_notes.id && s.seq == Some(msg_notes.seq))
    );

    // `%` and `_` are matched literally, not as SQL wildcards.
    let pct = bob.call(ListFiles { query: Some("100%".into()), ..Default::default() }).await.unwrap();
    assert_eq!(pct.files.iter().map(|f| f.id).collect::<Vec<_>>(), [report.id]);
    let underscore = bob.call(ListFiles { query: Some("q1_".into()), ..Default::default() }).await.unwrap();
    assert_eq!(underscore.files.iter().map(|f| f.id).collect::<Vec<_>>(), [report.id]);

    // Combines query with kind, from, and channel.
    let combined = bob
        .call(ListFiles {
            channel: Some(general),
            from: Some(ada.member()),
            kind: Some(FileKind::Pdf),
            query: Some("report".into()),
            after: None,
        })
        .await
        .unwrap();
    assert_eq!(combined.files.iter().map(|f| f.id).collect::<Vec<_>>(), [report.id]);

    // Guests cannot see public channels they aren't in; private channel filter is refused as NotFound.
    assert!(guest.call(ListFiles { query: Some("q1".into()), ..Default::default() }).await.unwrap().files.is_empty());
    assert_eq!(
        bob.refused(ListFiles { channel: Some(secret), query: Some("secret".into()), ..Default::default() }).await,
        ErrorCode::NotFound
    );

    // Null bytes and overly long queries are rejected.
    assert_eq!(ada.refused(ListFiles { query: Some("bad\0name".into()), ..Default::default() }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(ListFiles { query: Some("a".repeat(300)), ..Default::default() }).await, ErrorCode::Invalid);
}
