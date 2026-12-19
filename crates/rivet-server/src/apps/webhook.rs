//! Incoming webhooks (`POST /hooks/{id}/{secret}`), accepting Slack-compatible JSON or
//! form-encoded payloads and posting into one fixed channel as the app's bot.

use std::time::Instant;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use jiff::SignedDuration;
use rivet_core::channel::ChannelKind;
use rivet_core::message::MAX_TEXT;
use rivet_core::workspace::Role;
use rivet_core::{BotAppId, ChannelId, ErrorCode, MemberId, WebhookId, WorkspaceId, markup};
use serde::Deserialize;
use subtle::ConstantTimeEq as _;
use tracing::Instrument as _;

use crate::auth::{Actor, token_hash};
use crate::change::Change;
use crate::limits::Bucket;
use crate::metrics::Outcome;
use crate::{App, Error, links, messages, workspaces};

/// Fixed Prometheus method label for incoming webhook deliveries; webhook IDs and secrets never
/// enter metric labels.
const WEBHOOK_METHOD: &str = "webhooks.receive";

/// Maximum incoming webhook request body size (64 KiB).
pub(crate) const MAX_WEBHOOK_BODY: usize = 64 * 1024;

/// Mounts the incoming webhook HTTP endpoint without Axum's default body limit so oversized
/// requests consistently answer `413 payload_too_large` in plain text.
pub(super) fn http_routes() -> Router<App> {
    Router::new().route("/hooks/{id}/{secret}", post(receive).layer(DefaultBodyLimit::disable()))
}

/// Builds a Slack-like plain-text webhook response (`ok` or a short error token).
fn plain(status: StatusCode, body: &'static str) -> Response {
    (status, [(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"))], body).into_response()
}

/// Minimal pre-lock lookup row used to verify a webhook ID and secret before locking the workspace.
#[derive(Debug, sqlx::FromRow)]
struct LookupRow {
    /// Owning workspace ID.
    workspace_id: WorkspaceId,
    /// Stored SHA-256 hash of the active webhook secret.
    secret_hash: Vec<u8>,
    /// Revocation timestamp, if revoked.
    revoked_at: Option<jiff_sqlx::Timestamp>,
}

/// Full webhook, app, bot, and channel state re-read under the workspace lock.
#[derive(Debug, sqlx::FromRow)]
struct LockedWebhookRow {
    /// Stored SHA-256 hash of the active webhook secret.
    secret_hash: Vec<u8>,
    /// Revocation timestamp, if revoked.
    revoked_at: Option<jiff_sqlx::Timestamp>,
    /// Approximate last-used timestamp.
    last_used_at: Option<jiff_sqlx::Timestamp>,
    /// Owning app ID.
    app_id: BotAppId,
    /// App disable timestamp, if disabled.
    disabled_at: Option<jiff_sqlx::Timestamp>,
    /// Bot member ID that posts the message.
    bot_member_id: MemberId,
    /// Bot member deactivation timestamp, if deactivated.
    bot_deactivated_at: Option<jiff_sqlx::Timestamp>,
    /// Fixed target channel ID.
    channel_id: ChannelId,
    /// Channel kind (`public`, `private`, `dm`, `group`).
    channel_kind: ChannelKind,
    /// Channel archive timestamp, if archived.
    archived_at: Option<jiff_sqlx::Timestamp>,
    /// Whether the bot currently belongs to the target channel.
    bot_joined: bool,
}

/// Slack-compatible incoming webhook JSON payload.
///
/// `username` and `icon_emoji` are accepted so existing Slack integrations do not fail validation,
/// and intentionally ignored so webhooks always post under the app's bot identity and can never
/// impersonate another workspace member.
#[derive(Debug, Deserialize)]
struct SlackPayload {
    /// Primary message text in Slack mrkdwn.
    #[serde(default)]
    text: Option<String>,
    /// Accepted for Slack compatibility and ignored to prevent member impersonation.
    #[serde(default)]
    #[expect(dead_code, reason = "accepted for Slack payload compatibility and ignored")]
    username: Option<String>,
    /// Accepted for Slack compatibility and ignored to prevent member impersonation.
    #[serde(default)]
    #[expect(dead_code, reason = "accepted for Slack payload compatibility and ignored")]
    icon_emoji: Option<String>,
    /// Simple Block Kit blocks used as a text fallback when `text` is absent or empty.
    #[serde(default)]
    blocks: Vec<SlackBlock>,
    /// Legacy Slack attachments used as a text fallback when `text` and `blocks` are empty.
    #[serde(default)]
    attachments: Vec<SlackAttachment>,
}

/// Minimal subset of Slack Block Kit blocks supported for plain-text fallback extraction.
#[derive(Debug, Deserialize)]
struct SlackBlock {
    /// Block type such as `"header"`, `"section"`, `"context"`, or `"divider"`.
    #[serde(rename = "type", default)]
    kind: String,
    /// Primary text object for `header` and `section` blocks.
    #[serde(default)]
    text: Option<SlackText>,
    /// Two-column text fields in a `section` block.
    #[serde(default)]
    fields: Vec<SlackText>,
    /// Inline elements in a `context` block.
    #[serde(default)]
    elements: Vec<SlackElement>,
}

/// One Slack text object (`{"type": "mrkdwn" | "plain_text", "text": "..."}`).
#[derive(Debug, Deserialize)]
struct SlackText {
    /// The text content.
    #[serde(default)]
    text: String,
}

/// One element inside a Slack `context` block (may be a text object or an image).
#[derive(Debug, Deserialize)]
struct SlackElement {
    /// Text content when the element is a text object.
    #[serde(default)]
    text: Option<String>,
}

/// Legacy Slack attachment fields used as a fallback when `text` and `blocks` yield no text.
#[derive(Debug, Deserialize)]
struct SlackAttachment {
    /// Plain-text summary fallback.
    #[serde(default)]
    fallback: Option<String>,
    /// Optional attachment heading.
    #[serde(default)]
    title: Option<String>,
    /// Optional link URL for [`title`](Self::title).
    #[serde(default)]
    title_link: Option<String>,
    /// Optional attachment body.
    #[serde(default)]
    text: Option<String>,
}

/// Handles `POST /hooks/{id}/{secret}`, recording bounded metrics and a tracing span under the
/// fixed label [`WEBHOOK_METHOD`] without ever exposing the webhook ID or secret.
async fn receive(State(app): State<App>, Path((raw_id, secret)): Path<(String, String)>, headers: HeaderMap, body: Body) -> Response {
    let started = Instant::now();
    let span = tracing::info_span!("api.call", method = WEBHOOK_METHOD, outcome = tracing::field::Empty);
    let response = receive_inner(&app, raw_id, secret, headers, body).instrument(span.clone()).await;
    let outcome = outcome_for_status(response.status());
    span.record("outcome", outcome.as_str());
    app.metrics.record_api_call(WEBHOOK_METHOD, outcome, started.elapsed());
    response
}

/// Maps an incoming webhook HTTP status code into its bounded metric [`Outcome`].
fn outcome_for_status(status: StatusCode) -> Outcome {
    match status {
        StatusCode::OK => Outcome::Ok,
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE => Outcome::Invalid,
        StatusCode::UNAUTHORIZED => Outcome::Unauthenticated,
        StatusCode::FORBIDDEN => Outcome::Forbidden,
        StatusCode::NOT_FOUND => Outcome::NotFound,
        StatusCode::CONFLICT | StatusCode::GONE => Outcome::Conflict,
        StatusCode::TOO_MANY_REQUESTS => Outcome::RateLimited,
        _ => Outcome::Internal,
    }
}

/// Inner handler for `POST /hooks/{id}/{secret}` wrapped in metrics and tracing by [`receive`].
async fn receive_inner(app: &App, raw_id: String, secret: String, headers: HeaderMap, body: Body) -> Response {
    let Ok(webhook_id) = raw_id.parse::<WebhookId>() else {
        return plain(StatusCode::NOT_FOUND, "no_service");
    };

    // Look up the hook and compare its secret before touching `Bucket::Webhook` or reading the
    // body so an unauthenticated caller who knows only the ID (or probes made-up IDs) can never
    // exhaust a hook's rate limit or allocate counters for nonexistent hooks.
    let provided_hash = token_hash(&secret);
    let lookup: Option<LookupRow> = match sqlx::query_as("select workspace_id, secret_hash, revoked_at from webhooks where id = $1")
        .bind(webhook_id)
        .fetch_optional(&app.db)
        .await
    {
        Ok(row) => row,
        Err(error) => {
            tracing::error!(%error, "webhook lookup failed");
            return plain(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    };
    let Some(lookup) = lookup else {
        return plain(StatusCode::NOT_FOUND, "no_service");
    };
    let secret_ok = bool::from(lookup.secret_hash.as_slice().ct_eq(&provided_hash[..]));
    if !secret_ok || lookup.revoked_at.is_some() {
        return plain(StatusCode::NOT_FOUND, "no_service");
    }

    // Enforce the body size cap before rate-limit accounting or JSON parsing.
    let Ok(bytes) = to_bytes(body, MAX_WEBHOOK_BODY).await else {
        return plain(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    };

    if let Err(error) = app.limits.check(Bucket::Webhook, &webhook_id.to_string()).await {
        return match error {
            Error::Api(api) if api.code == ErrorCode::RateLimited => plain(StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            other => {
                tracing::error!(error = %other, "webhook rate limit check failed");
                plain(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
            }
        };
    }

    let payload = match parse_request_payload(&headers, &bytes) {
        Ok(payload) => payload,
        Err(err) => return plain(StatusCode::BAD_REQUEST, err),
    };
    let Some(raw_text) = extract_text(&payload) else {
        return plain(StatusCode::BAD_REQUEST, "no_text");
    };
    let converted = convert_slack_mrkdwn(&raw_text);
    let text = converted.trim();
    if text.is_empty() {
        return plain(StatusCode::BAD_REQUEST, "no_text");
    }
    if text.chars().count() > MAX_TEXT {
        return plain(StatusCode::BAD_REQUEST, "msg_too_long");
    }
    let mut mentions = markup::mentions(text);

    match post_under_lock(app, lookup.workspace_id, webhook_id, &provided_hash, text, &mut mentions).await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "webhook message delivery failed");
            plain(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

/// Re-verifies the webhook, app, bot membership, channel state, and mention policy under the
/// workspace lock, then posts the message and updates `last_used_at`.
async fn post_under_lock(
    app: &App,
    workspace: WorkspaceId,
    webhook_id: WebhookId,
    provided_hash: &[u8; 32],
    text: &str,
    mentions: &mut rivet_core::event::Mentions,
) -> crate::Result<Response> {
    let now = app.now();
    let mut change = Change::begin_background(app, workspace).await?;
    let row: Option<LockedWebhookRow> = sqlx::query_as(
        "select w.secret_hash, w.revoked_at, w.last_used_at,
                a.id as app_id, a.disabled_at, a.bot_member_id,
                m.deactivated_at as bot_deactivated_at,
                c.id as channel_id, c.kind as channel_kind, c.archived_at,
                exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = a.bot_member_id) as bot_joined
           from webhooks w
           join apps a on a.id = w.app_id
           join members m on m.id = a.bot_member_id
           join channels c on c.id = w.channel_id
          where w.id = $1 and w.workspace_id = $2",
    )
    .bind(webhook_id)
    .bind(workspace)
    .fetch_optional(change.db())
    .await?;

    let Some(row) = row else {
        return Ok(plain(StatusCode::NOT_FOUND, "no_service"));
    };
    let secret_ok = bool::from(row.secret_hash.as_slice().ct_eq(&provided_hash[..]));
    if !secret_ok || row.revoked_at.is_some() {
        return Ok(plain(StatusCode::NOT_FOUND, "no_service"));
    }
    if row.disabled_at.is_some() || row.bot_deactivated_at.is_some() {
        return Ok(plain(StatusCode::FORBIDDEN, "app_disabled"));
    }
    if row.channel_kind.is_direct() {
        return Ok(plain(StatusCode::NOT_FOUND, "channel_not_found"));
    }
    if row.archived_at.is_some() {
        return Ok(plain(StatusCode::GONE, "channel_is_archived"));
    }
    if !row.bot_joined {
        return Ok(plain(StatusCode::FORBIDDEN, "not_in_channel"));
    }
    let settings = workspaces::fetch_settings(change.db(), workspace).await?;
    if mentions.everyone && !settings.mention_everyone.allows(Role::Member) {
        return Ok(plain(StatusCode::FORBIDDEN, "not_allowed"));
    }

    let actor = Actor::for_webhook(workspace, row.bot_member_id, row.app_id);
    let message = messages::post_from_webhook(&mut change, &actor, row.channel_id, text, mentions, now).await?;
    let queued_links = links::sync_on_post(&mut change, message.id, text, settings.link_previews, now).await?;

    // Throttle `last_used_at` updates to match bot token touch cadence.
    let interval = SignedDuration::try_from(app.timing.bot_token_touch_interval).unwrap_or(SignedDuration::from_secs(5 * 60));
    let should_touch = row.last_used_at.is_none_or(|last| now.duration_since(last.to_jiff()) >= interval);
    if should_touch {
        sqlx::query("update webhooks set last_used_at = $2 where id = $1")
            .bind(webhook_id)
            .bind(jiff_sqlx::Timestamp::from(now))
            .execute(change.db())
            .await?;
    }

    change.commit().await?;
    if queued_links {
        app.links.wake();
    }
    Ok(plain(StatusCode::OK, "ok"))
}

/// Parses either a raw JSON body or an `application/x-www-form-urlencoded` body carrying
/// `payload=<json>`.
fn parse_request_payload(headers: &HeaderMap, bytes: &[u8]) -> Result<SlackPayload, &'static str> {
    let content_type = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if media_type.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        let raw_json = extract_form_payload(bytes).ok_or("invalid_payload")?;
        return serde_json::from_str(&raw_json).map_err(|_| "invalid_payload");
    }
    serde_json::from_slice(bytes).map_err(|_| "invalid_payload")
}

/// Extracts and percent-decodes the `payload` field from an `application/x-www-form-urlencoded`
/// body.
fn extract_form_payload(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    for pair in text.split('&') {
        let (key, value) = pair.split_once('=')?;
        if percent_decode_form(key).as_deref() == Some("payload") {
            return percent_decode_form(value);
        }
    }
    None
}

/// Decodes an `application/x-www-form-urlencoded` key or value (`+` as space, `%XX` as byte).
fn percent_decode_form(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_nibble(bytes[i + 1])?;
                let lo = hex_nibble(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Converts one ASCII hex digit byte into its numeric value (`0..=15`).
const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Picks the message body from a [`SlackPayload`]: `text` first, then a fallback built from simple
/// `blocks`, then a fallback built from `attachments` (`title`, `text`, or `fallback`).
fn extract_text(payload: &SlackPayload) -> Option<String> {
    if let Some(text) = payload.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(text.to_owned());
    }
    if let Some(from_blocks) = render_blocks(&payload.blocks) {
        return Some(from_blocks);
    }
    render_attachments(&payload.attachments)
}

/// Extracts readable text from simple `header`, `section`, and `context` blocks.
fn render_blocks(blocks: &[SlackBlock]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block.kind.as_str() {
            "header" => {
                if let Some(text) = block.text.as_ref().map(|t| t.text.trim()).filter(|s| !s.is_empty()) {
                    parts.push(format!("*{text}*"));
                }
            }
            "section" => {
                let mut lines: Vec<String> = Vec::new();
                if let Some(text) = block.text.as_ref().map(|t| t.text.trim()).filter(|s| !s.is_empty()) {
                    lines.push(text.to_owned());
                }
                for field in &block.fields {
                    let trimmed = field.text.trim();
                    if !trimmed.is_empty() {
                        lines.push(trimmed.to_owned());
                    }
                }
                if !lines.is_empty() {
                    parts.push(lines.join("\n"));
                }
            }
            "context" => {
                let items: Vec<&str> =
                    block.elements.iter().filter_map(|e| e.text.as_deref().map(str::trim)).filter(|s| !s.is_empty()).collect();
                if !items.is_empty() {
                    parts.push(items.join(" · "));
                }
            }
            _ => {}
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Extracts readable text from legacy Slack `attachments` using `title`, `text`, and `fallback`.
fn render_attachments(attachments: &[SlackAttachment]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for att in attachments {
        let title = att.title.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let body = att.text.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let mut lines: Vec<String> = Vec::new();
        if let Some(title) = title {
            let link = att.title_link.as_deref().map(str::trim).filter(|u| u.starts_with("http://") || u.starts_with("https://"));
            if let Some(url) = link {
                lines.push(format!("<{url}|{title}>"));
            } else {
                lines.push(format!("*{title}*"));
            }
        }
        if let Some(body) = body {
            lines.push(body.to_owned());
        }
        if lines.is_empty()
            && let Some(fallback) = att.fallback.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            lines.push(fallback.to_owned());
        }
        if !lines.is_empty() {
            parts.push(lines.join("\n"));
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Converts Slack mrkdwn entities that Rivet does not natively resolve (`<!date^...>`,
/// `<!subteam^...>`, non-UUID `<@U...|name>`, and non-UUID `<#C...|name>`) into readable Rivet
/// mrkdwn while preserving links, Rivet UUID mentions, `<!channel>`/`<!here>`/`<!everyone>`, and
/// all code spans and fenced code blocks verbatim.
pub(crate) fn convert_slack_mrkdwn(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    let mut in_fence = false;

    for (idx, line) in normalized.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if markup::advance_fence(line, &mut in_fence) {
            out.push_str(line);
            continue;
        }
        convert_line(line, &mut out);
    }
    out
}

/// Converts one non-fenced mrkdwn line into `out`, skipping inline code spans verbatim.
fn convert_line(line: &str, out: &mut String) {
    let mut i = 0;
    while i < line.len() {
        let rest = &line[i..];
        if rest.starts_with('`')
            && let Some(len) = markup::inline_code_len(rest)
        {
            out.push_str(&rest[..len]);
            i += len;
            continue;
        }
        if rest.starts_with('<')
            && let Some((len, replacement)) = convert_slack_entity(rest)
        {
            out.push_str(&replacement);
            i += len;
            continue;
        }
        let Some(ch) = rest.chars().next() else { break };
        out.push(ch);
        i += ch.len_utf8();
    }
}

/// Rewrites one Slack-specific `<...>` entity starting at index 0 of `rest`, returning its consumed
/// byte length and replacement text. Returns `None` when the token should stay untouched (links,
/// valid Rivet UUID mentions, `<!here>`/`<!channel>`/`<!everyone>`, or plain `<`).
fn convert_slack_entity(rest: &str) -> Option<(usize, String)> {
    let end = rest[1..].find(['>', '<', '\n'])? + 1;
    if !rest[end..].starts_with('>') {
        return None;
    }
    let inside = rest[1..end].trim();
    if inside.is_empty() {
        return None;
    }
    let (target, label) = inside.split_once('|').map_or((inside, None), |(t, l)| (t, Some(l)));

    if let Some(user_id) = target.strip_prefix('@') {
        // Leave valid Rivet member UUIDs untouched so `markup::parse` resolves them.
        if user_id.parse::<MemberId>().is_ok() {
            return None;
        }
        let shown = label.filter(|l| !l.is_empty()).unwrap_or(user_id);
        let cleaned = shown.trim_start_matches('@');
        return Some((end + 1, format!("@{cleaned}")));
    }

    if let Some(chan_id) = target.strip_prefix('#') {
        // Leave valid Rivet channel UUIDs untouched so `markup::parse` resolves them.
        if chan_id.parse::<ChannelId>().is_ok() {
            return None;
        }
        let shown = label.filter(|l| !l.is_empty()).unwrap_or(chan_id);
        let cleaned = shown.trim_start_matches('#');
        return Some((end + 1, format!("#{cleaned}")));
    }

    if let Some(special) = target.strip_prefix('!') {
        // Keep Rivet's own broadcast mentions intact so permission checks apply normally.
        if matches!(special, "here" | "channel" | "everyone") {
            return None;
        }
        if special.starts_with("date^") {
            let fallback = label.filter(|l| !l.is_empty()).unwrap_or(special);
            return Some((end + 1, fallback.to_owned()));
        }
        if special.starts_with("subteam^") {
            let shown = label.filter(|l| !l.is_empty()).unwrap_or("@group");
            return Some((end + 1, shown.to_owned()));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Confirms Slack mrkdwn converts Slack-only tokens while preserving Rivet mentions, links,
    /// broadcast mentions, and code spans/blocks.
    #[test]
    fn converts_slack_mrkdwn_and_preserves_code_and_rivet_entities() {
        let member = MemberId::new();
        let channel = ChannelId::new();
        let src = format!(
            "Hi <@U12345|alice> and <@{member}> in <#C999|deployments> (<#{channel}>)!\r\n\
             <!channel> <!subteam^S123|@oncall> at <!date^1700000000^{{date}}|Nov 14>\n\
             See <https://example.com/build|build #42> and `<@U12345|literal>`.\n\
             ```\n<!date^1^x|keep_inside_fence>\n```"
        );
        let converted = convert_slack_mrkdwn(&src);
        assert_eq!(
            converted,
            format!(
                "Hi @alice and <@{member}> in #deployments (<#{channel}>)!\n\
                 <!channel> @oncall at Nov 14\n\
                 See <https://example.com/build|build #42> and `<@U12345|literal>`.\n\
                 ```\n<!date^1^x|keep_inside_fence>\n```"
            )
        );
        assert!(markup::mentions(&converted).everyone);
        assert_eq!(markup::mentions(&converted).members, vec![member]);
    }

    /// Confirms JSON and form-encoded `payload=` bodies parse and fall back to blocks/attachments.
    #[test]
    fn parses_json_form_blocks_and_attachments_fallbacks() {
        let mut form_headers = HeaderMap::new();
        form_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/x-www-form-urlencoded; charset=utf-8"));
        let form_body =
            b"payload=%7B%22text%22%3A%22Deploy+done%21%22%2C%22username%22%3A%22Spoof%22%2C%22icon_emoji%22%3A%22%3Aghost%3A%22%7D";
        let payload = parse_request_payload(&form_headers, form_body).unwrap();
        assert_eq!(extract_text(&payload).as_deref(), Some("Deploy done!"));

        let blocks_json = br#"{
            "blocks": [
                {"type": "header", "text": {"type": "plain_text", "text": "Build failed"}},
                {"type": "section", "text": {"type": "mrkdwn", "text": "Branch *main*"}, "fields": [{"type": "mrkdwn", "text": "Job: lint"}]},
                {"type": "context", "elements": [{"type": "mrkdwn", "text": "CI"}]}
            ]
        }"#;
        let blocks_payload = parse_request_payload(&HeaderMap::new(), blocks_json).unwrap();
        assert_eq!(extract_text(&blocks_payload).as_deref(), Some("*Build failed*\n\nBranch *main*\nJob: lint\n\nCI"));

        let att_json = br#"{
            "attachments": [
                {"title": "Alert", "title_link": "https://alerts.example/1", "text": "CPU high", "fallback": "ignored"},
                {"fallback": "Fallback only"}
            ]
        }"#;
        let att_payload = parse_request_payload(&HeaderMap::new(), att_json).unwrap();
        assert_eq!(extract_text(&att_payload).as_deref(), Some("<https://alerts.example/1|Alert>\nCPU high\n\nFallback only"));

        let empty_payload = parse_request_payload(&HeaderMap::new(), br#"{"text": "   "}"#).unwrap();
        assert_eq!(extract_text(&empty_payload), None);
    }
}
