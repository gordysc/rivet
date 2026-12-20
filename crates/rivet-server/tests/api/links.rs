//! External link previews, fetch safety, caching, workspace settings, dismissal, and per-reader
//! same-workspace message link expansion.

use std::io::{Cursor, Write as _};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header::{CONTENT_ENCODING, CONTENT_TYPE, LOCATION};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use flate2::Compression;
use flate2::write::GzEncoder;
use image::{ImageFormat, Rgb, RgbImage};
use rivet_core::admin::{SetRole, UpdateWorkspaceSettings};
use rivet_core::channel::{Create as CreateChannel, Invite, Remove as RemoveChannelMember};
use rivet_core::links::{Expand, LinkPreview, MAX_PREVIEWS_PER_MESSAGE, MessageLink, RemovePreview};
use rivet_core::message::{Anchor, Delete, Edit, History, HistoryOutput};
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, Event, MessageId};
use rivet_server::app::AppOptions;
use rivet_server::bus::Bus;
use rivet_server::links::LinkPreviewOptions;
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::harness::{PATIENCE, Person, serve, serve_with};

/// Shared counters and synchronization hooks for the local test page server.
#[derive(Clone, Default)]
struct PageState {
    /// Total requests served by `/og`.
    og_hits: Arc<AtomicUsize>,
    /// Total requests served by `/broken`.
    broken_hits: Arc<AtomicUsize>,
    /// Total requests served by `/queued/{n}`.
    queued_hits: Arc<AtomicUsize>,
    /// Total requests served by `/disabled-check`.
    disabled_hits: Arc<AtomicUsize>,
    /// Address of a second loopback server that is NOT in `allowed_loopback_targets`.
    secret_addr: Option<SocketAddr>,
    /// Signalled when `/gated` receives a request.
    gated_arrived: Arc<Notify>,
    /// Released by a test to let `/gated` finish sending its HTML response.
    gated_release: Arc<Notify>,
}

/// Handle to a running local HTTP page server on loopback.
struct LocalPageServer {
    /// Bound `127.0.0.1:<port>` address.
    addr: SocketAddr,
    /// Shared counters and gates.
    state: PageState,
    /// Background server task aborted when dropped.
    task: tokio::task::JoinHandle<()>,
}

impl LocalPageServer {
    /// Starts a local page server serving test HTML, image, redirect, size, and timeout routes.
    async fn start(secret_addr: Option<SocketAddr>) -> Self {
        let state = PageState { secret_addr, ..PageState::default() };
        let router = Router::new()
            .route("/og", get(og_page))
            .route("/twitter", get(twitter_page))
            .route("/html", get(html_fallback_page))
            .route("/svg-img-page", get(svg_image_page))
            .route("/img.png", get(valid_png))
            .route("/img.svg", get(svg_payload))
            .route("/redir-ok", get(redirect_ok))
            .route("/redir-loop", get(redirect_loop))
            .route("/redir-private", get(redirect_private))
            .route("/redir-metadata", get(redirect_metadata))
            .route("/redir-secret", get(redirect_secret))
            .route("/too-large", get(too_large_body))
            .route("/gzip-bomb", get(gzip_bomb_body))
            .route("/slow", get(slow_page))
            .route("/wrong-type-json", get(wrong_type_json))
            .route("/wrong-type-text", get(wrong_type_text))
            .route("/wrong-type-svg", get(wrong_type_svg))
            .route("/broken", get(broken_page))
            .route("/disabled-check", get(disabled_check_page))
            .route("/gated", get(gated_page))
            .route("/queued/{n}", get(queued_page))
            .route("/p1", get(numbered_page))
            .route("/p2", get(numbered_page))
            .route("/p3", get(numbered_page))
            .route("/p4", get(numbered_page))
            .with_state(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { addr, state, task }
    }

    /// Formats a URL for `path` on this local page server.
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for LocalPageServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts a minimal loopback HTTP server that counts every request it receives.
async fn start_secret_server() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let router = Router::new().fallback(get(move || {
        let hits = Arc::clone(&hits_clone);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            html_response("<title>Top Secret</title>")
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (addr, hits, task)
}

/// Builds a `text/html` HTTP 200 response.
fn html_response(body: impl Into<String>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "text/html; charset=utf-8".parse().unwrap());
    (StatusCode::OK, headers, body.into()).into_response()
}

/// Serves an Open Graph page with HTML entities, Twitter fallbacks, and a valid PNG image.
async fn og_page(State(state): State<PageState>) -> Response {
    state.og_hits.fetch_add(1, Ordering::SeqCst);
    html_response(
        r#"<!doctype html><html><head>
            <title>HTML Title</title>
            <meta name="twitter:title" content="Twitter Title">
            <meta property="og:site_name" content="Acme &amp; Co">
            <meta property="og:title" content="Rivet &mdash; Team Chat &#x27;26">
            <meta property="og:description" content="Self-hosted chat &lt;fast&gt; and safe.">
            <meta property="og:image" content="/img.png">
        </head><body>ok</body></html>"#,
    )
}

/// Serves a page with only Twitter Card metadata and `<title>`.
async fn twitter_page() -> Response {
    html_response(
        r#"<html><head>
            <title>Fallback Title</title>
            <meta name="twitter:title" content="Twitter Card Title">
            <meta name="twitter:description" content="Twitter summary text.">
        </head></html>"#,
    )
}

/// Serves a page with only `<title>` and `<meta name="description">`.
async fn html_fallback_page() -> Response {
    html_response(
        r#"<html><head>
            <title>  Plain HTML Title  </title>
            <meta name="description" content="Plain HTML description.">
        </head></html>"#,
    )
}

/// Serves an Open Graph page whose `og:image` points at an SVG payload (which must be rejected).
async fn svg_image_page() -> Response {
    html_response(
        r#"<html><head>
            <meta property="og:title" content="Page With SVG Image">
            <meta property="og:image" content="/img.svg">
        </head></html>"#,
    )
}

/// Serves a tiny valid RGB PNG image.
async fn valid_png() -> Response {
    let img = RgbImage::from_pixel(24, 16, Rgb([40, 120, 200]));
    let mut bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "image/png".parse().unwrap());
    (StatusCode::OK, headers, bytes).into_response()
}

/// Serves an SVG document claiming to be an image.
async fn svg_payload() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "image/svg+xml".parse().unwrap());
    (StatusCode::OK, headers, "<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>").into_response()
}

/// Redirects cleanly to `/html` (1 hop, within the 3-hop cap).
async fn redirect_ok() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, "/html".parse().unwrap());
    (StatusCode::FOUND, headers).into_response()
}

/// Redirects endlessly to itself to trigger the 3-redirect limit.
async fn redirect_loop() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, "/redir-loop".parse().unwrap());
    (StatusCode::FOUND, headers).into_response()
}

/// Redirects to an RFC 1918 private address.
async fn redirect_private() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, "http://10.0.0.1/secret".parse().unwrap());
    (StatusCode::FOUND, headers).into_response()
}

/// Redirects to the cloud metadata address.
async fn redirect_metadata() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, "http://169.254.169.254/latest/meta-data/".parse().unwrap());
    (StatusCode::FOUND, headers).into_response()
}

/// Redirects to a second loopback server not listed in `allowed_loopback_targets`.
async fn redirect_secret(State(state): State<PageState>) -> Response {
    let target = format!("http://{}/secret", state.secret_addr.unwrap());
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, target.parse().unwrap());
    (StatusCode::FOUND, headers).into_response()
}

/// Sends an uncompressed HTML body larger than the test limit.
async fn too_large_body() -> Response {
    let padding = "x".repeat(64 * 1024);
    html_response(format!("<html><head><title>Huge</title></head><body>{padding}</body></html>"))
}

/// Sends a small gzipped body that decompresses past the test limit.
async fn gzip_bomb_body() -> Response {
    let html = format!("<html><head><title>Bomb</title></head><body>{}</body></html>", "A".repeat(80 * 1024));
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(html.as_bytes()).unwrap();
    let compressed = enc.finish().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "text/html; charset=utf-8".parse().unwrap());
    headers.insert(CONTENT_ENCODING, "gzip".parse().unwrap());
    (StatusCode::OK, headers, compressed).into_response()
}

/// Sleeps longer than the test fetch timeout before answering.
async fn slow_page() -> Response {
    tokio::time::sleep(Duration::from_secs(3)).await;
    html_response("<title>Too Slow</title>")
}

/// Responds with `application/json` instead of HTML.
async fn wrong_type_json() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    (StatusCode::OK, headers, r#"{"title":"not html"}"#).into_response()
}

/// Responds with `text/plain` instead of HTML.
async fn wrong_type_text() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "text/plain".parse().unwrap());
    (StatusCode::OK, headers, "<title>Plain Text</title>").into_response()
}

/// Responds with `image/svg+xml` instead of HTML.
async fn wrong_type_svg() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "image/svg+xml".parse().unwrap());
    (StatusCode::OK, headers, "<svg><title>SVG</title></svg>").into_response()
}

/// Responds with HTTP 500 while counting hits so tests can assert failure caching.
async fn broken_page(State(state): State<PageState>) -> Response {
    state.broken_hits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
}

/// Counts hits for testing that disabled workspace previews never touch the network.
async fn disabled_check_page(State(state): State<PageState>) -> Response {
    state.disabled_hits.fetch_add(1, Ordering::SeqCst);
    html_response("<title>Should Not Fetch</title>")
}

/// Signals arrival, then waits for the test to release it before returning HTML.
async fn gated_page(State(state): State<PageState>) -> Response {
    state.gated_arrived.notify_one();
    state.gated_release.notified().await;
    html_response(r#"<html><head><meta property="og:title" content="Arrived Late"></head></html>"#)
}

/// Counts the request and answers after a third of a second, so that a few of them outlast a lease.
async fn queued_page(State(state): State<PageState>) -> Response {
    state.queued_hits.fetch_add(1, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    html_response(r#"<html><head><meta property="og:title" content="Queued Page"></head></html>"#)
}

/// Simple distinct HTML page for multi-link cap tests.
async fn numbered_page() -> Response {
    html_response(r#"<html><head><meta property="og:title" content="Numbered Page"></head></html>"#)
}

/// Starts a Rivet server configured to allow fetching from `page_addr` with fast test timeouts.
async fn serve_with_page(db: PgPool, page_addr: SocketAddr, max_html_bytes: usize, total_timeout: Duration) -> String {
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        links: LinkPreviewOptions {
            allowed_loopback_targets: vec![page_addr],
            max_html_bytes,
            total_timeout,
            connect_timeout: total_timeout,
            poll_interval: Duration::from_millis(50),
            ..LinkPreviewOptions::default()
        },
        ..AppOptions::default()
    };
    serve_with(db, Bus::local(), options).await
}

/// Waits until all queued rows in `link_fetch_jobs` have been processed and removed.
async fn wait_jobs_drained(db: &PgPool) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let count: i64 = sqlx::query_scalar("select count(*) from link_fetch_jobs").fetch_one(db).await.unwrap();
        if count == 0 {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "expected link_fetch_jobs to drain, still {count} left");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits on `gw` for the next [`Event::LinkPreviewsUpdated`] targeting `message`.
async fn next_previews(gw: &mut crate::harness::Gateway, message: MessageId) -> Vec<LinkPreview> {
    loop {
        if let (_, Event::LinkPreviewsUpdated { message: id, previews, .. }) = gw.event().await
            && id == message
        {
            return previews;
        }
    }
}

/// Reads the latest page of history for `channel`.
async fn read_history(person: &Person, channel: ChannelId) -> HistoryOutput {
    person.call(History { channel, thread: None, from: Anchor::Latest, limit: 100 }).await.unwrap()
}

/// Sends a `GET` request to a server-relative preview image path with `person`'s credentials.
async fn get_preview_image(person: &Person, path: &str) -> reqwest::Response {
    let mut req = person.http.get(format!("http://{}{path}", person.address));
    if let Some(token) = &person.token {
        req = req.bearer_auth(token.expose());
    }
    if let Some(entry) = &person.workspace {
        req = req.header(WORKSPACE_HEADER, entry.workspace.id.to_string());
    }
    req.send().await.unwrap()
}

/// Preview arrives in the background with OG/Twitter/HTML fallbacks, entity decoding, proxied
/// image access checks, SVG image rejection, code-block ignoring, per-message cap, and caching.
#[sqlx::test]
async fn preview_arrives_with_metadata_image_access_checks_and_caching(db: PgPool) {
    let pages = LocalPageServer::start(None).await;
    let address = serve_with_page(db.clone(), pages.addr, 1024 * 1024, Duration::from_secs(5)).await;

    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;

    let mut bob_gw = bob.listen().await;
    let mut ada_gw = ada.listen().await;

    // 1. OG page in `#secret`: preview arrives asynchronously with proxied image.
    let og_url = pages.url("/og");
    let secret_msg = ada.post(secret, &format!("check {og_url}")).await;
    assert!(secret_msg.previews.is_empty(), "posting must not wait for background fetch");
    let previews = next_previews(&mut ada_gw, secret_msg.id).await;
    assert_eq!(previews.len(), 1);
    let p = &previews[0];
    assert_eq!(p.url, og_url);
    assert_eq!(p.site_name.as_deref(), Some("Acme & Co"));
    assert_eq!(p.title.as_deref(), Some("Rivet — Team Chat '26"));
    assert_eq!(p.description.as_deref(), Some("Self-hosted chat <fast> and safe."));
    let image_path = p.image.as_deref().expect("OG PNG should be proxied and stored");
    assert!(image_path.starts_with("/links/images/"));
    assert_eq!((p.image_width, p.image_height), (Some(24), Some(16)));

    // Image access check matches files: Ada in `#secret` gets 200 image/jpeg with nosniff + sandbox CSP;
    // Bob (not in `#secret`), Gus (guest), and Eve (other workspace) all get 404.
    let ada_img = get_preview_image(&ada, image_path).await;
    assert_eq!(ada_img.status(), StatusCode::OK);
    assert_eq!(ada_img.headers().get(CONTENT_TYPE).unwrap(), "image/jpeg");
    assert_eq!(ada_img.headers().get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(ada_img.headers().get("content-security-policy").unwrap(), "sandbox; default-src 'none'");
    assert_eq!(get_preview_image(&bob, image_path).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get_preview_image(&gus, image_path).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get_preview_image(&eve, image_path).await.status(), StatusCode::NOT_FOUND);

    // 2. Posting the exact same URL again in the same workspace uses `link_cache` (no second HTTP hit).
    assert_eq!(pages.state.og_hits.load(Ordering::SeqCst), 1);
    let cached_msg = ada.post(general, &format!("again {og_url}")).await;
    let cached_previews = next_previews(&mut bob_gw, cached_msg.id).await;
    assert_eq!(cached_previews[0].title.as_deref(), Some("Rivet — Team Chat '26"));
    assert_eq!(pages.state.og_hits.load(Ordering::SeqCst), 1, "cache must avoid a second fetch in the same workspace");

    // 3. Another workspace has its own isolated cache and fetches freshly.
    let eve_general = eve.channel("general").await;
    let mut eve_gw = eve.listen().await;
    let eve_msg = eve.post(eve_general, &format!("other ws {og_url}")).await;
    let eve_previews = next_previews(&mut eve_gw, eve_msg.id).await;
    assert_eq!(eve_previews[0].title.as_deref(), Some("Rivet — Team Chat '26"));
    assert_eq!(pages.state.og_hits.load(Ordering::SeqCst), 2, "cache must be isolated per workspace");

    // 4. Twitter Card fallback, HTML `<title>`/`description` fallback, and SVG `og:image` rejection.
    let tw_msg = ada.post(general, &pages.url("/twitter")).await;
    let tw = next_previews(&mut bob_gw, tw_msg.id).await;
    assert_eq!(tw[0].title.as_deref(), Some("Twitter Card Title"));
    assert_eq!(tw[0].description.as_deref(), Some("Twitter summary text."));

    let html_msg = ada.post(general, &pages.url("/html")).await;
    let html = next_previews(&mut bob_gw, html_msg.id).await;
    assert_eq!(html[0].title.as_deref(), Some("Plain HTML Title"));
    assert_eq!(html[0].description.as_deref(), Some("Plain HTML description."));

    let svg_msg = ada.post(general, &pages.url("/svg-img-page")).await;
    let svg = next_previews(&mut bob_gw, svg_msg.id).await;
    assert_eq!(svg[0].title.as_deref(), Some("Page With SVG Image"));
    assert!(svg[0].image.is_none(), "SVG preview image must never be stored or served");

    // 5. Redirect within 3 hops succeeds.
    let redir_msg = ada.post(general, &pages.url("/redir-ok")).await;
    let redir = next_previews(&mut bob_gw, redir_msg.id).await;
    assert_eq!(redir[0].title.as_deref(), Some("Plain HTML Title"));

    // 6. Links inside inline code or fenced code do not fetch previews, and messages cap previews.
    let code_only = ada.post(general, &format!("`{}`\n```\n{}\n```", pages.url("/p1"), pages.url("/p2"))).await;
    let multi = ada.post(general, &format!("{} {} {} {}", pages.url("/p1"), pages.url("/p2"), pages.url("/p3"), pages.url("/p4"))).await;
    wait_jobs_drained(&db).await;
    let hist = read_history(&ada, general).await.messages;
    let code_loaded = hist.iter().find(|m| m.id == code_only.id).unwrap();
    assert!(code_loaded.previews.is_empty());
    let multi_loaded = hist.iter().find(|m| m.id == multi.id).unwrap();
    assert_eq!(multi_loaded.previews.len(), MAX_PREVIEWS_PER_MESSAGE);

    // 7. Failures are cached too: posting `/broken` twice hits the page server only once.
    let _ = ada.post(general, &pages.url("/broken")).await;
    wait_jobs_drained(&db).await;
    assert_eq!(pages.state.broken_hits.load(Ordering::SeqCst), 1);
    let _ = ada.post(general, &pages.url("/broken")).await;
    wait_jobs_drained(&db).await;
    assert_eq!(pages.state.broken_hits.load(Ordering::SeqCst), 1, "failed fetch must be cached");
}

/// Editing out a link drops its preview (both after attachment and while a slow fetch is in flight),
/// and removing a preview by the sender or an admin keeps it gone across edits.
#[sqlx::test]
async fn edit_removal_and_sender_or_admin_dismissal(db: PgPool) {
    let pages = LocalPageServer::start(None).await;
    let address = serve_with_page(db.clone(), pages.addr, 1024 * 1024, Duration::from_secs(5)).await;

    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;

    let mut bob_gw = bob.listen().await;

    // 1. Edit that removes a link drops its attached preview immediately.
    let url = pages.url("/html");
    let m1 = ada.post(general, &format!("read {url}")).await;
    let previews = next_previews(&mut bob_gw, m1.id).await;
    assert_eq!(previews.len(), 1);
    let edited = ada.call(Edit { message: m1.id, text: "link removed".into(), blocks: None }).await.unwrap();
    assert!(edited.previews.is_empty());

    // 2. Edit that removes a link while its fetch is in flight prevents the preview from attaching.
    let gated_url = pages.url("/gated");
    let m2 = ada.post(general, &format!("in flight {gated_url}")).await;
    tokio::time::timeout(PATIENCE, pages.state.gated_arrived.notified()).await.expect("gated request should arrive");
    ada.call(Edit { message: m2.id, text: "edited before fetch finished".into(), blocks: None }).await.unwrap();
    pages.state.gated_release.notify_one();
    // Wait until the in-flight fetch actually finishes writing `link_cache`, then verify `m2` got no preview.
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let status: Option<String> =
            sqlx::query_scalar("select status from link_cache where url = $1").bind(&gated_url).fetch_optional(&db).await.unwrap();
        if status.as_deref() == Some("ok") {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "gated fetch should finish and cache");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_jobs_drained(&db).await;
    // Give `attach_preview` a chance to finish its post-cache check; any workspace write serializes behind it.
    let _ = ada.call(Edit { message: m2.id, text: "edited before fetch finished (confirmed)".into(), blocks: None }).await.unwrap();
    let hist = read_history(&ada, general).await.messages;
    assert!(hist.iter().find(|m| m.id == m2.id).unwrap().previews.is_empty());

    // 3. Sender removes a preview; another regular member cannot; cross-workspace gets NotFound;
    //    editing the message afterwards does NOT bring the removed preview back.
    let m3 = bob.post(general, &format!("mine {url}")).await;
    assert_eq!(next_previews(&mut bob_gw, m3.id).await.len(), 1);
    assert_eq!(carol.refused(RemovePreview { message: m3.id, url: Some(url.clone()) }).await, ErrorCode::Forbidden);
    assert_eq!(eve.refused(RemovePreview { message: m3.id, url: Some(url.clone()) }).await, ErrorCode::NotFound);

    bob.call(RemovePreview { message: m3.id, url: Some(url.clone()) }).await.unwrap();
    assert!(next_previews(&mut bob_gw, m3.id).await.is_empty());

    // Edit text while keeping the same URL: the dismissed preview must not come back.
    let still_dismissed = bob.call(Edit { message: m3.id, text: format!("edited copy {url}"), blocks: None }).await.unwrap();
    assert!(still_dismissed.previews.is_empty());
    wait_jobs_drained(&db).await;
    let hist = read_history(&bob, general).await.messages;
    assert!(hist.iter().find(|m| m.id == m3.id).unwrap().previews.is_empty());

    // 4. An admin/owner can remove someone else's preview.
    let m4 = bob.post(general, &format!("admin removable {}", pages.url("/twitter"))).await;
    assert_eq!(next_previews(&mut bob_gw, m4.id).await.len(), 1);
    ada.call(RemovePreview { message: m4.id, url: None }).await.unwrap();
    assert!(next_previews(&mut bob_gw, m4.id).await.is_empty());
}

/// Refuses redirects to private/unallowed addresses, redirect loops, oversized bodies (plain and
/// gzip-compressed), slow pages, and non-HTML content types.
#[sqlx::test]
async fn safety_checks_refuse_private_redirects_large_bodies_slow_pages_and_bad_types(db: PgPool) {
    let (secret_addr, secret_hits, secret_task) = start_secret_server().await;
    let pages = LocalPageServer::start(Some(secret_addr)).await;
    // Use a 16 KiB HTML body cap and 300 ms total timeout so oversized and slow tests run fast.
    let address = serve_with_page(db.clone(), pages.addr, 16 * 1024, Duration::from_millis(300)).await;

    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let mut gw = ada.listen().await;

    let bad_paths = [
        "/redir-private",
        "/redir-metadata",
        "/redir-secret",
        "/redir-loop",
        "/too-large",
        "/gzip-bomb",
        "/slow",
        "/wrong-type-json",
        "/wrong-type-text",
        "/wrong-type-svg",
    ];
    let mut posted_ids = Vec::new();
    for path in bad_paths {
        let msg = ada.post(general, &pages.url(path)).await;
        posted_ids.push((path, msg.id));
    }

    wait_jobs_drained(&db).await;
    let hist = read_history(&ada, general).await.messages;
    for (path, id) in posted_ids {
        let msg = hist.iter().find(|m| m.id == id).unwrap();
        assert!(msg.previews.is_empty(), "{path} must not attach a preview");
    }
    assert_eq!(secret_hits.load(Ordering::SeqCst), 0, "redirect to unallowed loopback server must never connect");

    // Drain any posted events and verify no LinkPreviewsUpdated ever arrived.
    let mut unexpected_preview = false;
    let dm_check = async {
        // Trigger a self-DM read fence through `assert_quiet` only after draining the posted events.
        let mut seen_posts = 0usize;
        while seen_posts < bad_paths.len() {
            match gw.event().await.1 {
                Event::MessagePosted { .. } => seen_posts += 1,
                Event::LinkPreviewsUpdated { .. } => unexpected_preview = true,
                _ => {}
            }
        }
        gw.assert_quiet().await;
    };
    dm_check.await;
    assert!(!unexpected_preview);
    secret_task.abort();
}

/// On default production options (no loopback allowlist), non-public addresses by name and by
/// number are refused without connecting.
#[sqlx::test]
async fn default_options_refuse_non_public_addresses_by_name_and_number(db: PgPool) {
    let (secret_addr, secret_hits, secret_task) = start_secret_server().await;
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    let urls = [
        "http://localhost/secret".to_owned(),
        "http://127.0.0.1/secret".to_owned(),
        format!("http://{secret_addr}/secret"),
        "http://10.0.0.1/internal".to_owned(),
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        "http://[::1]/secret".to_owned(),
    ];
    let mut ids = Vec::new();
    for url in &urls {
        ids.push((url.clone(), ada.post(general, url).await.id));
    }

    wait_jobs_drained(&db).await;
    let hist = read_history(&ada, general).await.messages;
    for (url, id) in ids {
        assert!(hist.iter().find(|m| m.id == id).unwrap().previews.is_empty(), "{url} must be refused");
    }
    assert_eq!(secret_hits.load(Ordering::SeqCst), 0, "non-public target must never receive a connection");
    secret_task.abort();
}

/// Same-workspace message links expand per reader on read NOW with zero hint for unreadable
/// targets, never appear in gateway events, and never expand across workspaces.
#[sqlx::test]
async fn same_workspace_message_expansion_respects_permissions_and_workspace_isolation(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let general = ada.channel("general").await;
    let random = ada.channel("random").await;
    // Put Gus in `#general` only (not `#random` and not `#secret`).
    ada.call(SetRole { member: gus.member(), role: Role::Guest, channels: vec![general], guest_expires_at: None }).await.unwrap();
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;

    let secret_msg = ada.post(secret, "launch codes are 42").await;
    let random_msg = ada.post(random, "public random announcement").await;
    let eve_general = eve.channel("general").await;
    let eve_msg = eve.post(eve_general, "other workspace secret").await;

    let ws_a = ada.workspace.as_ref().unwrap().workspace.id;
    let ws_b = eve.workspace.as_ref().unwrap().workspace.id;

    let secret_link = MessageLink::for_message(ws_a, &secret_msg).to_url_string();
    let random_link = MessageLink::for_message(ws_a, &random_msg).to_url_string();
    let other_ws_link = MessageLink::for_message(ws_b, &eve_msg).to_url_string();

    let mut bob_gw = bob.listen().await;
    let post = ada.post(general, &format!("links: {secret_link} {random_link} {other_ws_link}")).await;

    // 1. Gateway event must NEVER contain the expanded message text or external previews for it.
    let posted_event_msg = bob_gw.message().await;
    assert_eq!(posted_event_msg.id, post.id);
    assert!(posted_event_msg.previews.is_empty());

    // 2. Ada (in `#secret` and `#random`) sees both same-workspace links expanded, never ws_b.
    let ada_hist = read_history(&ada, general).await;
    assert_eq!(ada_hist.expansions.len(), 2);
    let secret_exp = ada_hist.expansions.iter().find(|e| e.message == secret_msg.id).unwrap();
    assert_eq!(secret_exp.source, post.id);
    assert_eq!(secret_exp.channel, secret);
    assert_eq!(secret_exp.channel_name, "secret");
    assert_eq!(secret_exp.author, ada.member());
    assert_eq!(secret_exp.created_at, secret_msg.created_at);
    assert_eq!(secret_exp.text, "launch codes are 42");
    assert!(!ada_hist.expansions.iter().any(|e| e.message == eve_msg.id), "other workspace must never expand");

    // 3. Bob (regular member, NOT in `#secret`) sees ONLY `#random`, with zero hint of `#secret`.
    let bob_hist = read_history(&bob, general).await;
    assert_eq!(bob_hist.expansions.len(), 1);
    assert_eq!(bob_hist.expansions[0].message, random_msg.id);
    let bob_direct = bob.call(Expand { messages: vec![post.id] }).await.unwrap();
    assert_eq!(bob_direct.expansions.len(), 1);
    assert_eq!(bob_direct.expansions[0].message, random_msg.id);

    // 4. Gus (guest in `#general` only) cannot read `#random` OR `#secret`, so gets empty expansions.
    let gus_hist = read_history(&gus, general).await;
    assert!(gus_hist.expansions.is_empty());
    assert!(gus.call(Expand { messages: vec![post.id] }).await.unwrap().expansions.is_empty());

    // 5. Inviting Bob to `#secret` makes the expansion appear immediately; removing him hides it again.
    ada.call(Invite { channel: secret, members: vec![bob.member()] }).await.unwrap();
    let bob_with_access = bob.call(Expand { messages: vec![post.id] }).await.unwrap();
    assert_eq!(bob_with_access.expansions.len(), 2);
    ada.call(RemoveChannelMember { channel: secret, member: bob.member() }).await.unwrap();
    let bob_after_removal = bob.call(Expand { messages: vec![post.id] }).await.unwrap();
    assert_eq!(bob_after_removal.expansions.len(), 1);
    assert_eq!(bob_after_removal.expansions[0].message, random_msg.id);

    // 6. Deleting the linked message stops it from expanding for everyone.
    ada.call(Delete { message: secret_msg.id }).await.unwrap();
    let ada_after_delete = read_history(&ada, general).await;
    assert_eq!(ada_after_delete.expansions.len(), 1);
    assert_eq!(ada_after_delete.expansions[0].message, random_msg.id);

    // 7. Another workspace calling `links.expand` with `post.id` gets empty expansions.
    assert!(eve.call(Expand { messages: vec![post.id] }).await.unwrap().expansions.is_empty());

    // 8. Removing an expansion hides it for everyone and tells connected readers, without the text.
    ada.call(RemovePreview { message: post.id, url: Some(random_link.clone()) }).await.unwrap();
    let dismissed = loop {
        if let (_, Event::LinkPreviewsUpdated { message, dismissed, .. }) = bob_gw.event().await
            && message == post.id
        {
            break dismissed;
        }
    };
    assert_eq!(dismissed, [random_link]);
    assert!(bob.call(Expand { messages: vec![post.id] }).await.unwrap().expansions.is_empty());
}

/// Links that wait for a free slot aren't fetched twice, even when the wait is longer than a lease.
#[sqlx::test]
async fn waiting_links_are_fetched_once(db: PgPool) {
    let pages = LocalPageServer::start(None).await;
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        links: LinkPreviewOptions {
            allowed_loopback_targets: vec![pages.addr],
            poll_interval: Duration::from_millis(50),
            lease_ttl: Duration::from_secs(1),
            max_workspace_fetches: 1,
            ..LinkPreviewOptions::default()
        },
        ..AppOptions::default()
    };
    let address = serve_with(db.clone(), Bus::local(), options).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;

    // Six pages at 300 ms each, one at a time, take longer than the one-second lease.
    let mut posted = Vec::new();
    for n in [0, 3] {
        let urls = [n, n + 1, n + 2].map(|page| pages.url(&format!("/queued/{page}")));
        posted.push(ada.post(general, &urls.join(" ")).await.id);
    }
    wait_jobs_drained(&db).await;

    let history = read_history(&ada, general).await.messages;
    for id in posted {
        assert_eq!(history.iter().find(|m| m.id == id).unwrap().previews.len(), 3);
    }
    assert_eq!(pages.state.queued_hits.load(Ordering::SeqCst), 6);
}

/// Turning `link_previews` off in workspace settings stops outbound fetches; only admins/owners can toggle it.
#[sqlx::test]
async fn workspace_setting_turns_previews_off(db: PgPool) {
    let pages = LocalPageServer::start(None).await;
    let address = serve_with_page(db.clone(), pages.addr, 1024 * 1024, Duration::from_secs(5)).await;

    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    assert!(ada.boot().await.workspace.settings.link_previews);

    // Non-admins cannot change workspace settings.
    assert_eq!(bob.refused(UpdateWorkspaceSettings { link_previews: Some(false), ..Default::default() }).await, ErrorCode::Forbidden);

    // Owner/admin turns previews off.
    let updated = ada.call(UpdateWorkspaceSettings { link_previews: Some(false), ..Default::default() }).await.unwrap();
    assert!(!updated.settings.link_previews);
    assert!(!bob.boot().await.workspace.settings.link_previews);

    let msg = ada.post(general, &pages.url("/disabled-check")).await;
    wait_jobs_drained(&db).await;
    let hist = read_history(&ada, general).await.messages;
    assert!(hist.iter().find(|m| m.id == msg.id).unwrap().previews.is_empty());
    assert_eq!(pages.state.disabled_hits.load(Ordering::SeqCst), 0, "disabled setting must not hit remote server");

    // Re-enabling previews fetches new links normally.
    let reenabled = ada.call(UpdateWorkspaceSettings { link_previews: Some(true), ..Default::default() }).await.unwrap();
    assert!(reenabled.settings.link_previews);
    let mut gw = ada.listen().await;
    let msg2 = ada.post(general, &pages.url("/disabled-check")).await;
    let previews = next_previews(&mut gw, msg2.id).await;
    assert_eq!(previews[0].title.as_deref(), Some("Should Not Fetch"));
    assert_eq!(pages.state.disabled_hits.load(Ordering::SeqCst), 1);
}
