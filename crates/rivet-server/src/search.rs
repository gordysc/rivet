//! Message search, file search, and the quick switcher.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use rivet_core::canvas::CanvasSummary;
use rivet_core::channel::Channel;
use rivet_core::file::File;
use rivet_core::markup::{self, Block, Inline};
use rivet_core::member::Member;
use rivet_core::message::Message;
use rivet_core::search::{
    AuthorFilter, CanvasHit, Canvases, CanvasesOutput, DEFAULT_PAGE, DEFAULT_QUICK_PAGE, Day, Excerpt, FileHit, Files, FilesOutput, Has,
    Highlight, InFilter, Is, MAX_FILTERS, MAX_PAGE, MAX_QUERY, MAX_QUICK_PAGE, MAX_TERMS, MessageHit, Messages, MessagesOutput, Query,
    Quick, QuickChannel, QuickOutput, Sort,
};
use rivet_core::{ApiError, CanvasId, CanvasSeq, ChannelId, EventSeq, FileId, GroupId, MemberId, MessageId};
use sqlx::{PgConnection, Postgres, QueryBuilder, Transaction};

use crate::auth::Actor;
use crate::canvases::push_readable_canvas;
use crate::channels::ChannelRow;
use crate::files::FileRow;
use crate::members::{self, MemberRow, member_columns};
use crate::messages as msg_store;
use crate::rpc::Rpc;
use crate::{App, Error, Result};

/// Target character length of a search excerpt window.
const EXCERPT_CHARS: usize = 200;
/// Characters of context kept before the first match when windowing a long message.
const EXCERPT_LEAD: usize = 60;
/// Maximum byte length of an encoded pagination cursor.
const MAX_CURSOR_BYTES: usize = 128;

/// The methods of [`rivet_core::search`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(messages).on(files).on(canvases).on(quick)
}

/// Restricts channel `alias` to channels in `actor.workspace` that `actor` may read: channels
/// they're in, plus public channels when they aren't a guest.
fn push_readable_channel(qb: &mut QueryBuilder<Postgres>, actor: &Actor, alias: &'static str) {
    qb.push(alias).push(".workspace_id = ").push_bind(actor.workspace);
    if actor.can_read_public_channels() {
        qb.push(" and (")
            .push(alias)
            .push(".kind = 'public' or exists (select 1 from channel_members cm where cm.channel_id = ")
            .push(alias)
            .push(".id and cm.member_id = ")
            .push_bind(actor.member)
            .push("))");
    } else {
        qb.push(" and exists (select 1 from channel_members cm where cm.channel_id = ")
            .push(alias)
            .push(".id and cm.member_id = ")
            .push_bind(actor.member)
            .push(")");
    }
}

/// Converts a Postgres `statement_timeout` cancellation (`57014`) raised anywhere inside a search
/// handler — including shared helpers such as `messages::fetch_many` or `members::visible_ids` —
/// into an actionable message for the caller.
fn map_search_error(error: Error) -> Error {
    if let Error::Internal(ref inner) = error
        && inner.chain().any(|cause| {
            cause
                .downcast_ref::<sqlx::Error>()
                .and_then(sqlx::Error::as_database_error)
                .is_some_and(|db| db.code().as_deref() == Some("57014"))
        })
    {
        return ApiError::invalid("That search took too long. Try a narrower query.").into();
    }
    error
}

/// Opens a repeatable-read, read-only snapshot via [`App::snapshot`] and sets a local statement
/// timeout inside that same transaction so multi-statement reads see one moment and heavy searches
/// stay bounded.
async fn begin_search(app: &App) -> Result<Transaction<'static, Postgres>> {
    let mut tx = app.snapshot().await?;
    let timeout_ms = app.search_timeout.as_millis().clamp(1, u128::from(i32::MAX.unsigned_abs())).to_string();
    sqlx::query("select set_config('statement_timeout', $1, true)").bind(timeout_ms).execute(&mut *tx).await?;
    Ok(tx)
}

/// Keyset position for [`messages`].
#[derive(Clone, Copy, Debug)]
enum MessageCursor {
    /// Ranked match position: exact `ts_rank_cd` bits plus breaking `seq`.
    Relevance {
        /// Exact `real` rank score from the previous page's last row.
        rank: f32,
        /// Workspace event position of the previous page's last row.
        seq: EventSeq,
    },
    /// Reverse chronological position by workspace event sequence.
    Newest {
        /// Workspace event position of the previous page's last row.
        seq: EventSeq,
    },
}

impl MessageCursor {
    /// Encodes this cursor as an opaque URL-safe base64 token.
    fn encode(self) -> String {
        let raw = match self {
            Self::Relevance { rank, seq } => format!("r:{:08x}:{}", rank.to_bits(), seq.0),
            Self::Newest { seq } => format!("n:{}", seq.0),
        };
        URL_SAFE_NO_PAD.encode(raw.as_bytes())
    }

    /// Decodes a cursor token and verifies that it matches `sort`.
    fn decode(encoded: &str, sort: Sort) -> Result<Self> {
        let raw = decode_cursor_raw(encoded)?;
        let bad = || Error::from(ApiError::invalid("That search cursor isn't valid."));
        match sort {
            Sort::Newest => {
                let seq = raw.strip_prefix("n:").ok_or_else(bad)?.parse::<i64>().map_err(|_| bad())?;
                Ok(Self::Newest { seq: EventSeq(seq) })
            }
            Sort::Relevance => {
                let rest = raw.strip_prefix("r:").ok_or_else(bad)?;
                let (hex, seq_str) = rest.split_once(':').ok_or_else(bad)?;
                let rank = parse_rank_hex(hex)?;
                let seq = seq_str.parse::<i64>().map_err(|_| bad())?;
                Ok(Self::Relevance { rank, seq: EventSeq(seq) })
            }
        }
    }
}

/// Keyset position for [`files`].
#[derive(Clone, Copy, Debug)]
enum FileCursor {
    /// Ranked match position: exact `ts_rank_cd` bits plus UUIDv7 `FileId`.
    Relevance {
        /// Exact `real` rank score from the previous page's last row.
        rank: f32,
        /// UUIDv7 ID of the previous page's last file.
        id: FileId,
    },
    /// Reverse chronological position by UUIDv7 `FileId`.
    Newest {
        /// UUIDv7 ID of the previous page's last file.
        id: FileId,
    },
}

impl FileCursor {
    /// Encodes this cursor as an opaque URL-safe base64 token.
    fn encode(self) -> String {
        let raw = match self {
            Self::Relevance { rank, id } => format!("fr:{:08x}:{id}", rank.to_bits()),
            Self::Newest { id } => format!("fn:{id}"),
        };
        URL_SAFE_NO_PAD.encode(raw.as_bytes())
    }

    /// Decodes a file cursor token and verifies that it matches `sort`.
    fn decode(encoded: &str, sort: Sort) -> Result<Self> {
        let raw = decode_cursor_raw(encoded)?;
        let bad = || Error::from(ApiError::invalid("That search cursor isn't valid."));
        match sort {
            Sort::Newest => {
                let id = raw.strip_prefix("fn:").ok_or_else(bad)?.parse::<FileId>().map_err(|_| bad())?;
                Ok(Self::Newest { id })
            }
            Sort::Relevance => {
                let rest = raw.strip_prefix("fr:").ok_or_else(bad)?;
                let (hex, id_str) = rest.split_once(':').ok_or_else(bad)?;
                let rank = parse_rank_hex(hex)?;
                let id = id_str.parse::<FileId>().map_err(|_| bad())?;
                Ok(Self::Relevance { rank, id })
            }
        }
    }
}

/// Validates cursor byte length and decodes URL-safe base64 into UTF-8.
fn decode_cursor_raw(encoded: &str) -> Result<String> {
    let bad = || Error::from(ApiError::invalid("That search cursor isn't valid."));
    if encoded.len() > MAX_CURSOR_BYTES {
        return Err(bad());
    }
    let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| bad())?;
    String::from_utf8(bytes).map_err(|_| bad())
}

/// Parses an 8-digit lowercase hex IEEE-754 `f32` rank score and rejects non-finite or negative values.
fn parse_rank_hex(hex: &str) -> Result<f32> {
    let bad = || Error::from(ApiError::invalid("That search cursor isn't valid."));
    if hex.len() != 8 {
        return Err(bad());
    }
    let bits = u32::from_str_radix(hex, 16).map_err(|_| bad())?;
    let rank = f32::from_bits(bits);
    if !rank.is_finite() || rank < 0.0 {
        return Err(bad());
    }
    Ok(rank)
}

/// Inclusive lower bound and exclusive upper bound for `created_at`.
#[derive(Clone, Copy, Debug, Default)]
struct TimeWindow {
    /// Inclusive lower bound (`created_at >= since`).
    since: Option<Timestamp>,
    /// Exclusive upper bound (`created_at < until`).
    until: Option<Timestamp>,
}

impl TimeWindow {
    /// Resolves `on:`, `after:` and `before:` dates in `tz` relative to `now`, returning `None`
    /// when the resulting interval is empty.
    fn from_query(query: &Query, tz: &TimeZone, now: Timestamp) -> Result<Option<Self>> {
        let today = tz.to_datetime(now).date();
        let resolve_day = |day: Day| -> Result<jiff::civil::Date> {
            match day {
                Day::Today => Ok(today),
                Day::Yesterday => today.yesterday().map_err(|_| ApiError::invalid("That date is out of range.").into()),
                Day::Date(date) => Ok(date),
            }
        };
        let day_start = |date: jiff::civil::Date| -> Result<Timestamp> {
            date.to_zoned_datetime(tz.clone())
                .map(|z| z.timestamp())
                .map_err(|_| ApiError::invalid("That date is out of range in the given time zone.").into())
        };
        let next_day_start = |date: jiff::civil::Date| -> Result<Timestamp> {
            let tomorrow = date.tomorrow().map_err(|_| ApiError::invalid("That date is out of range."))?;
            day_start(tomorrow)
        };

        let mut window = Self::default();
        if let Some(day) = query.on {
            let d = resolve_day(day)?;
            window.tighten_since(day_start(d)?);
            window.tighten_until(next_day_start(d)?);
        }
        if let Some(day) = query.after {
            let d = resolve_day(day)?;
            window.tighten_since(next_day_start(d)?);
        }
        if let Some(day) = query.before {
            let d = resolve_day(day)?;
            window.tighten_until(day_start(d)?);
        }
        if let (Some(since), Some(until)) = (window.since, window.until)
            && since >= until
        {
            return Ok(None);
        }
        Ok(Some(window))
    }

    /// Raises `since` to at least `ts`.
    fn tighten_since(&mut self, ts: Timestamp) {
        self.since = Some(self.since.map_or(ts, |prev| prev.max(ts)));
    }

    /// Lowers `until` to at most `ts`.
    fn tighten_until(&mut self, ts: Timestamp) {
        self.until = Some(self.until.map_or(ts, |prev| prev.min(ts)));
    }
}

/// Parses an optional IANA time zone name, defaulting to UTC when omitted or blank.
fn parse_zone(zone: Option<&str>) -> Result<TimeZone> {
    let Some(name) = zone.map(str::trim).filter(|z| !z.is_empty()) else {
        return Ok(TimeZone::UTC);
    };
    TimeZone::get(name).map_err(|_| ApiError::invalid("That isn't a recognised time zone.").into())
}

/// Parsed and validated search parameters shared by [`messages`] and [`files`].
struct PreparedQuery {
    /// Parsed query AST.
    query: Query,
    /// Resolved `created_at` bounds in the caller's time zone.
    window: TimeWindow,
    /// Clamped page size.
    limit: usize,
}

/// Validates query length, null bytes, term/filter limits, time zone and date bounds. Returns
/// `None` when the query is empty or has an empty date window.
fn prepare_query(raw: &str, zone: Option<&str>, limit: Option<u16>, now: Timestamp) -> Result<Option<PreparedQuery>> {
    if raw.contains('\0') {
        return Err(ApiError::invalid("Search queries can't contain null bytes.").into());
    }
    if raw.chars().count() > MAX_QUERY {
        return Err(ApiError::invalid(format!("Search queries can be up to {MAX_QUERY} characters.")).into());
    }
    let tz = parse_zone(zone)?;
    let limit = usize::from(limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE));

    let query = Query::parse(raw);
    if query.is_empty() {
        return Ok(None);
    }
    if query.term_count() > MAX_TERMS {
        return Err(ApiError::invalid(format!("Search queries can use up to {MAX_TERMS} words and phrases.")).into());
    }
    if query.filter_count() > MAX_FILTERS {
        return Err(ApiError::invalid(format!("Search queries can use up to {MAX_FILTERS} filters.")).into());
    }
    let Some(window) = TimeWindow::from_query(&query, &tz, now)? else {
        return Ok(None);
    };
    Ok(Some(PreparedQuery { query, window, limit }))
}

/// Handles `search.messages`: full-text and filtered message search in one repeatable-read snapshot.
async fn messages(app: App, actor: Actor, req: Messages) -> Result<MessagesOutput> {
    messages_inner(app, actor, req).await.map_err(map_search_error)
}

/// Inner implementation of [`messages`] so any timeout from any statement converts at the handler edge.
async fn messages_inner(app: App, actor: Actor, req: Messages) -> Result<MessagesOutput> {
    let cursor = req.after.as_deref().map(|c| MessageCursor::decode(c, req.sort)).transpose()?;
    let now = app.now();
    let Some(prepared) = prepare_query(&req.query, req.zone.as_deref(), req.limit, now)? else {
        return Ok(MessagesOutput { hits: Vec::new(), next: None });
    };

    let mut tx = begin_search(&app).await?;
    let actor = actor.refresh(&mut tx, now).await?;

    let authors = resolve_authors(&mut tx, &actor, &prepared.query.from).await?;
    if authors.as_ref().is_some_and(Vec::is_empty) {
        tx.commit().await?;
        return Ok(MessagesOutput { hits: Vec::new(), next: None });
    }
    let channels = resolve_channels(&mut tx, &actor, &prepared.query.r#in).await?;
    if channels.as_ref().is_some_and(Vec::is_empty) {
        tx.commit().await?;
        return Ok(MessagesOutput { hits: Vec::new(), next: None });
    }

    let filter = MessageFilter {
        query: &prepared.query,
        window: prepared.window,
        authors: authors.as_deref(),
        channels: channels.as_deref(),
        sort: req.sort,
        cursor,
        limit: prepared.limit,
    };
    let mut matches = find_message_ids(&mut tx, &actor, &filter).await?;
    let more = matches.len() > prepared.limit;
    matches.truncate(prepared.limit);
    if matches.is_empty() {
        tx.commit().await?;
        return Ok(MessagesOutput { hits: Vec::new(), next: None });
    }

    let next = matches.last().filter(|_| more).map(|last| {
        let cursor = match req.sort {
            Sort::Relevance => MessageCursor::Relevance { rank: last.rank, seq: last.seq },
            Sort::Newest => MessageCursor::Newest { seq: last.seq },
        };
        cursor.encode()
    });

    let msg_ids: Vec<MessageId> = matches.iter().map(|r| r.id).collect();
    let mut chan_ids: Vec<ChannelId> = matches.iter().map(|r| r.channel_id).collect();
    chan_ids.sort_unstable();
    chan_ids.dedup();

    let mut msg_map = msg_store::fetch_many(&mut tx, &msg_ids).await?;
    let chan_map = fetch_channels(&mut tx, &chan_ids).await?;
    let names = load_mention_names(&mut tx, &actor, msg_map.values()).await?;
    tx.commit().await?;

    let mut hits = Vec::with_capacity(matches.len());
    for row in matches {
        let (Some(message), Some(channel)) = (msg_map.remove(&row.id), chan_map.get(&row.channel_id).cloned()) else {
            continue;
        };
        let mut plain = markup::plain(
            &message.text,
            |id| names.members.get(&id).cloned().unwrap_or_else(|| "someone".into()),
            |id| names.channels.get(&id).cloned().unwrap_or_else(|| "channel".into()),
            |id| names.groups.get(&id).cloned().unwrap_or_else(|| "group".into()),
        );
        if let Some(forwarded) = &message.forwarded {
            let fwd_plain = markup::plain(
                &forwarded.text,
                |id| names.members.get(&id).cloned().unwrap_or_else(|| "someone".into()),
                |id| names.channels.get(&id).cloned().unwrap_or_else(|| "channel".into()),
                |id| names.groups.get(&id).cloned().unwrap_or_else(|| "group".into()),
            );
            if !fwd_plain.is_empty() {
                if !plain.is_empty() {
                    plain.push(' ');
                }
                plain.push_str(&fwd_plain);
            }
        }
        let excerpt = build_excerpt(&plain, &prepared.query.words, &prepared.query.phrases);
        hits.push(MessageHit { message, channel, excerpt });
    }

    Ok(MessagesOutput { hits, next })
}

/// Handles `search.files`: finds shared files by name in channels the caller may read.
async fn files(app: App, actor: Actor, req: Files) -> Result<FilesOutput> {
    files_inner(app, actor, req).await.map_err(map_search_error)
}

/// Keyset position for [`canvases`].
#[derive(Clone, Copy, Debug)]
enum CanvasCursor {
    /// Ranked match position: exact `ts_rank_cd` bits, `updated_at` micros, and `CanvasId`.
    Relevance {
        /// Exact `real` rank score from the previous page's last row.
        rank: f32,
        /// Microseconds since Unix epoch of `updated_at`.
        updated_micros: i64,
        /// Canvas ID breaking ties.
        id: CanvasId,
    },
    /// Reverse chronological position by `(updated_at, id)`.
    Newest {
        /// Microseconds since Unix epoch of `updated_at`.
        updated_micros: i64,
        /// Canvas ID breaking ties.
        id: CanvasId,
    },
}

impl CanvasCursor {
    /// Encodes this cursor as an opaque URL-safe base64 token.
    fn encode(self) -> String {
        let raw = match self {
            Self::Relevance { rank, updated_micros, id } => format!("cr:{:08x}:{updated_micros}:{id}", rank.to_bits()),
            Self::Newest { updated_micros, id } => format!("cn:{updated_micros}:{id}"),
        };
        URL_SAFE_NO_PAD.encode(raw.as_bytes())
    }

    /// Decodes a canvas search cursor token and checks that it matches `sort`.
    fn decode(encoded: &str, sort: Sort) -> Result<Self> {
        let raw = decode_cursor_raw(encoded)?;
        let bad = || Error::from(ApiError::invalid("That search cursor isn't valid."));
        match sort {
            Sort::Newest => {
                let rest = raw.strip_prefix("cn:").ok_or_else(bad)?;
                let (micros_str, id_str) = rest.split_once(':').ok_or_else(bad)?;
                let updated_micros = micros_str.parse::<i64>().map_err(|_| bad())?;
                let id = id_str.parse::<CanvasId>().map_err(|_| bad())?;
                Ok(Self::Newest { updated_micros, id })
            }
            Sort::Relevance => {
                let rest = raw.strip_prefix("cr:").ok_or_else(bad)?;
                let (hex, rest) = rest.split_once(':').ok_or_else(bad)?;
                let (micros_str, id_str) = rest.split_once(':').ok_or_else(bad)?;
                let rank = parse_rank_hex(hex)?;
                let updated_micros = micros_str.parse::<i64>().map_err(|_| bad())?;
                let id = id_str.parse::<CanvasId>().map_err(|_| bad())?;
                Ok(Self::Relevance { rank, updated_micros, id })
            }
        }
    }
}

/// One matching row returned by the canvas full-text search query.
#[derive(Debug, sqlx::FromRow)]
struct CanvasMatchRow {
    /// Canvas ID.
    id: CanvasId,
    /// Owning channel, if any.
    channel_id: Option<ChannelId>,
    /// Owner member ID.
    owner_id: MemberId,
    /// Canvas title.
    title: String,
    /// Current per-canvas operation sequence.
    seq: CanvasSeq,
    /// Plain searchable text extracted from live blocks.
    plain_text: String,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last update timestamp.
    updated_at: jiff_sqlx::Timestamp,
    /// Last editor member ID.
    updated_by: MemberId,
    /// Exact `ts_rank_cd` score (`0.0` when sorting by newest or without positive terms).
    rank: f32,
}

/// Handles `search.canvases`: full-text search over canvas titles and block text.
async fn canvases(app: App, actor: Actor, req: Canvases) -> Result<CanvasesOutput> {
    canvases_inner(app, actor, req).await.map_err(map_search_error)
}

/// Inner implementation of [`canvases`] so statement timeouts convert uniformly at the handler edge.
async fn canvases_inner(app: App, actor: Actor, req: Canvases) -> Result<CanvasesOutput> {
    let cursor = req.after.as_deref().map(|c| CanvasCursor::decode(c, req.sort)).transpose()?;
    let now = app.now();
    let Some(prepared) = prepare_query(&req.query, req.zone.as_deref(), req.limit, now)? else {
        return Ok(CanvasesOutput { hits: Vec::new(), next: None });
    };

    let mut tx = begin_search(&app).await?;
    let actor = actor.refresh(&mut tx, now).await?;

    let authors = resolve_authors(&mut tx, &actor, &prepared.query.from).await?;
    if authors.as_ref().is_some_and(Vec::is_empty) {
        tx.commit().await?;
        return Ok(CanvasesOutput { hits: Vec::new(), next: None });
    }
    let channels = resolve_channels(&mut tx, &actor, &prepared.query.r#in).await?;
    if channels.as_ref().is_some_and(Vec::is_empty) {
        tx.commit().await?;
        return Ok(CanvasesOutput { hits: Vec::new(), next: None });
    }

    let query = &prepared.query;
    let has_positive = !query.words.is_empty() || !query.phrases.is_empty();
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "select c.id, c.channel_id, c.owner_id, c.title, c.seq, c.plain_text, c.created_at, c.updated_at, c.updated_by, ",
    );
    if has_positive && req.sort == Sort::Relevance {
        qb.push("ts_rank_cd(c.search_tsv, search_build_query(")
            .push_bind(query.words.clone())
            .push(", ")
            .push_bind(query.phrases.clone())
            .push("))::real as rank");
    } else {
        qb.push("0::real as rank");
    }
    qb.push(" from canvases c where ");
    push_readable_canvas(&mut qb, &actor, "c");

    if has_positive {
        qb.push(" and c.search_tsv @@ search_build_query(")
            .push_bind(query.words.clone())
            .push(", ")
            .push_bind(query.phrases.clone())
            .push(")");
    }
    if !query.excluded.is_empty() {
        qb.push(" and not coalesce(c.search_tsv @@ search_build_excluded(").push_bind(query.excluded.clone()).push("), false)");
    }
    if let Some(authors) = authors.as_deref() {
        qb.push(" and c.owner_id = any(").push_bind(authors.to_vec()).push(")");
    }
    if let Some(channels) = channels.as_deref() {
        qb.push(" and (c.channel_id = any(")
            .push_bind(channels.to_vec())
            .push(") or exists (select 1 from canvas_channel_shares ccs where ccs.canvas_id = c.id and ccs.channel_id = any(")
            .push_bind(channels.to_vec())
            .push(")))");
    }
    if let Some(since) = prepared.window.since {
        qb.push(" and c.updated_at >= ").push_bind(jiff_sqlx::Timestamp::from(since));
    }
    if let Some(until) = prepared.window.until {
        qb.push(" and c.updated_at < ").push_bind(jiff_sqlx::Timestamp::from(until));
    }

    match (req.sort, cursor) {
        (Sort::Relevance, Some(CanvasCursor::Relevance { rank, updated_micros, id })) => {
            let ts = Timestamp::from_microsecond(updated_micros).map_err(|_| ApiError::invalid("That search cursor isn't valid."))?;
            if has_positive {
                qb.push(" and (ts_rank_cd(c.search_tsv, search_build_query(")
                    .push_bind(query.words.clone())
                    .push(", ")
                    .push_bind(query.phrases.clone())
                    .push("))::real, c.updated_at, c.id) < (")
                    .push_bind(rank)
                    .push(", ")
                    .push_bind(jiff_sqlx::Timestamp::from(ts))
                    .push(", ")
                    .push_bind(id)
                    .push(")");
            } else {
                qb.push(" and (0::real, c.updated_at, c.id) < (")
                    .push_bind(rank)
                    .push(", ")
                    .push_bind(jiff_sqlx::Timestamp::from(ts))
                    .push(", ")
                    .push_bind(id)
                    .push(")");
            }
        }
        (Sort::Newest, Some(CanvasCursor::Newest { updated_micros, id })) => {
            let ts = Timestamp::from_microsecond(updated_micros).map_err(|_| ApiError::invalid("That search cursor isn't valid."))?;
            qb.push(" and (c.updated_at, c.id) < (").push_bind(jiff_sqlx::Timestamp::from(ts)).push(", ").push_bind(id).push(")");
        }
        _ => {}
    }

    match req.sort {
        Sort::Relevance => qb.push(" order by rank desc, c.updated_at desc, c.id desc"),
        Sort::Newest => qb.push(" order by c.updated_at desc, c.id desc"),
    };
    let fetch = i64::try_from(prepared.limit + 1).unwrap_or(i64::from(MAX_PAGE) + 1);
    qb.push(" limit ").push_bind(fetch);

    let mut matches: Vec<CanvasMatchRow> = qb.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;

    let more = matches.len() > prepared.limit;
    matches.truncate(prepared.limit);
    let next = matches.last().filter(|_| more).map(|last| {
        let updated_micros = last.updated_at.to_jiff().as_microsecond();
        let cur = match req.sort {
            Sort::Relevance => CanvasCursor::Relevance { rank: last.rank, updated_micros, id: last.id },
            Sort::Newest => CanvasCursor::Newest { updated_micros, id: last.id },
        };
        cur.encode()
    });

    let mut hits = Vec::with_capacity(matches.len());
    for row in matches {
        let combined = match (row.title.is_empty(), row.plain_text.is_empty()) {
            (false, false) => format!("{} — {}", row.title, row.plain_text),
            (false, true) => row.title.clone(),
            (true, _) => row.plain_text.clone(),
        };
        let excerpt = build_excerpt(&combined, &prepared.query.words, &prepared.query.phrases);
        let canvas = CanvasSummary {
            id: row.id,
            channel: row.channel_id,
            owner: row.owner_id,
            title: row.title,
            seq: row.seq,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            updated_by: row.updated_by,
        };
        hits.push(CanvasHit { canvas, excerpt });
    }

    Ok(CanvasesOutput { hits, next })
}

/// Inner implementation of [`files`] so any timeout from any statement converts at the handler edge.
async fn files_inner(app: App, actor: Actor, req: Files) -> Result<FilesOutput> {
    let cursor = req.after.as_deref().map(|c| FileCursor::decode(c, req.sort)).transpose()?;
    let now = app.now();
    let Some(prepared) = prepare_query(&req.query, req.zone.as_deref(), req.limit, now)? else {
        return Ok(FilesOutput { hits: Vec::new(), next: None });
    };

    let mut tx = begin_search(&app).await?;
    let actor = actor.refresh(&mut tx, now).await?;

    let authors = resolve_authors(&mut tx, &actor, &prepared.query.from).await?;
    if authors.as_ref().is_some_and(Vec::is_empty) {
        tx.commit().await?;
        return Ok(FilesOutput { hits: Vec::new(), next: None });
    }
    let channels = resolve_channels(&mut tx, &actor, &prepared.query.r#in).await?;
    if channels.as_ref().is_some_and(Vec::is_empty) {
        tx.commit().await?;
        return Ok(FilesOutput { hits: Vec::new(), next: None });
    }

    let filter = FileFilter {
        query: &prepared.query,
        window: prepared.window,
        authors: authors.as_deref(),
        channels: channels.as_deref(),
        sort: req.sort,
        cursor,
        limit: prepared.limit,
    };
    let mut matches = find_file_ids(&mut tx, &actor, &filter).await?;
    let more = matches.len() > prepared.limit;
    matches.truncate(prepared.limit);
    if matches.is_empty() {
        tx.commit().await?;
        return Ok(FilesOutput { hits: Vec::new(), next: None });
    }

    let next = matches.last().filter(|_| more).map(|last| {
        let cursor = match req.sort {
            Sort::Relevance => FileCursor::Relevance { rank: last.rank, id: last.id },
            Sort::Newest => FileCursor::Newest { id: last.id },
        };
        cursor.encode()
    });

    let file_ids: Vec<FileId> = matches.iter().map(|r| r.id).collect();
    let mut chan_ids: Vec<ChannelId> = matches.iter().map(|r| r.channel_id).collect();
    chan_ids.sort_unstable();
    chan_ids.dedup();

    let mut file_map = fetch_files(&mut tx, &file_ids).await?;
    let chan_map = fetch_channels(&mut tx, &chan_ids).await?;
    tx.commit().await?;

    let mut hits = Vec::with_capacity(matches.len());
    for row in matches {
        let (Some(mut file), Some(channel)) = (file_map.remove(&row.id), chan_map.get(&row.channel_id).cloned()) else {
            continue;
        };
        file.name = row.name;
        let excerpt = build_excerpt(&file.name, &prepared.query.words, &prepared.query.phrases);
        hits.push(FileHit { file, channel, message: row.message_id, thread: row.thread_id, seq: Some(row.seq), excerpt });
    }

    Ok(FilesOutput { hits, next })
}

/// Fetches a batch of channels from `channel_view`, keyed by [`ChannelId`].
async fn fetch_channels(db: &mut PgConnection, ids: &[ChannelId]) -> Result<HashMap<ChannelId, Channel>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<ChannelRow> = sqlx::query_as("select * from channel_view where id = any($1)").bind(ids).fetch_all(db).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let channel: Channel = row.into();
            (channel.id, channel)
        })
        .collect())
}

/// Fetches a batch of files by ID, keyed by [`FileId`].
async fn fetch_files(db: &mut PgConnection, ids: &[FileId]) -> Result<HashMap<FileId, File>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<FileRow> = sqlx::query_as(
        "select id, name, size, media_type, kind, width, height,
                thumbnail_key is not null as has_thumbnail, uploaded_by, created_at
           from files where id = any($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let file: File = row.into();
            (file.id, file)
        })
        .collect())
}

/// One matching row from the message search query before hydrating full views.
#[derive(Debug, sqlx::FromRow)]
struct MatchRow {
    /// Message ID.
    id: MessageId,
    /// Channel containing the message.
    channel_id: ChannelId,
    /// Workspace event position used for deterministic tie-breaking and cursors.
    seq: EventSeq,
    /// Exact `ts_rank_cd` score (`0.0` when sorting by newest or with no text terms).
    rank: f32,
}

/// Resolved parameters for [`find_message_ids`].
struct MessageFilter<'a> {
    /// Parsed search query.
    query: &'a Query,
    /// Resolved `created_at` bounds.
    window: TimeWindow,
    /// Author IDs resolved from `from:` filters, or `None` when unfiltered.
    authors: Option<&'a [MemberId]>,
    /// Channel IDs resolved from `in:` filters, or `None` when unfiltered.
    channels: Option<&'a [ChannelId]>,
    /// Requested result ordering.
    sort: Sort,
    /// Keyset cursor from the previous page, if any.
    cursor: Option<MessageCursor>,
    /// Maximum hits to return (fetches `limit + 1` to detect a next page).
    limit: usize,
}

/// Runs the ranked or chronological message search query with channel permissions checked in SQL.
async fn find_message_ids(db: &mut PgConnection, actor: &Actor, filter: &MessageFilter<'_>) -> Result<Vec<MatchRow>> {
    let query = filter.query;
    let has_positive = !query.words.is_empty() || !query.phrases.is_empty();
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("select m.id, m.channel_id, m.seq, ");
    if has_positive && filter.sort == Sort::Relevance {
        qb.push("ts_rank_cd(m.search_tsv, search_build_query(")
            .push_bind(query.words.clone())
            .push(", ")
            .push_bind(query.phrases.clone())
            .push("))::real as rank");
    } else {
        qb.push("0::real as rank");
    }
    qb.push(" from messages m join channels c on c.id = m.channel_id where m.workspace_id = ")
        .push_bind(actor.workspace)
        .push(" and m.deleted_at is null and m.kind in ('text', 'action') and ");
    push_readable_channel(&mut qb, actor, "c");

    if has_positive {
        qb.push(" and m.search_tsv @@ search_build_query(")
            .push_bind(query.words.clone())
            .push(", ")
            .push_bind(query.phrases.clone())
            .push(")");
    }
    if !query.excluded.is_empty() {
        qb.push(" and not coalesce(m.search_tsv @@ search_build_excluded(").push_bind(query.excluded.clone()).push("), false)");
    }
    if let Some(authors) = filter.authors {
        qb.push(" and m.author_id = any(").push_bind(authors.to_vec()).push(")");
    }
    if let Some(channels) = filter.channels {
        qb.push(" and m.channel_id = any(").push_bind(channels.to_vec()).push(")");
    }
    if let Some(since) = filter.window.since {
        qb.push(" and m.created_at >= ").push_bind(jiff_sqlx::Timestamp::from(since));
    }
    if let Some(until) = filter.window.until {
        qb.push(" and m.created_at < ").push_bind(jiff_sqlx::Timestamp::from(until));
    }
    push_message_property_filters(&mut qb, query, true);

    match (filter.sort, filter.cursor) {
        (Sort::Relevance, Some(MessageCursor::Relevance { rank, seq })) => {
            if has_positive {
                qb.push(" and (ts_rank_cd(m.search_tsv, search_build_query(")
                    .push_bind(query.words.clone())
                    .push(", ")
                    .push_bind(query.phrases.clone())
                    .push("))::real, m.seq) < (")
                    .push_bind(rank)
                    .push(", ")
                    .push_bind(seq)
                    .push(")");
            } else {
                qb.push(" and (0::real, m.seq) < (").push_bind(rank).push(", ").push_bind(seq).push(")");
            }
        }
        (Sort::Newest, Some(MessageCursor::Newest { seq })) => {
            qb.push(" and m.seq < ").push_bind(seq);
        }
        _ => {}
    }

    match filter.sort {
        Sort::Relevance => qb.push(" order by rank desc, m.seq desc"),
        Sort::Newest => qb.push(" order by m.seq desc"),
    };
    let fetch = i64::try_from(filter.limit + 1).unwrap_or(i64::from(MAX_PAGE) + 1);
    qb.push(" limit ").push_bind(fetch);

    Ok(qb.build_query_as::<MatchRow>().fetch_all(db).await?)
}

/// One matching row from the file search query before hydrating full views.
#[derive(Debug, sqlx::FromRow)]
struct FileMatchRow {
    /// File ID (UUIDv7, unique and ordered by upload time).
    id: FileId,
    /// Channel where the file was shared or forwarded.
    channel_id: ChannelId,
    /// Non-deleted message carrying the file (original or forwarded).
    message_id: MessageId,
    /// Thread root message ID when the carrying message is a thread reply.
    thread_id: Option<MessageId>,
    /// Workspace event sequence of the carrying message.
    seq: EventSeq,
    /// File name at that place (live name for direct shares, snapshotted name for forwards).
    name: String,
    /// Exact `ts_rank_cd` score (`0.0` when sorting by newest or with no text terms).
    rank: f32,
}

/// Resolved parameters for [`find_file_ids`].
struct FileFilter<'a> {
    /// Parsed search query.
    query: &'a Query,
    /// Resolved `created_at` bounds.
    window: TimeWindow,
    /// Uploader IDs resolved from `from:` filters, or `None` when unfiltered.
    authors: Option<&'a [MemberId]>,
    /// Channel IDs resolved from `in:` filters, or `None` when unfiltered.
    channels: Option<&'a [ChannelId]>,
    /// Requested result ordering.
    sort: Sort,
    /// Keyset cursor from the previous page, if any.
    cursor: Option<FileCursor>,
    /// Maximum hits to return (fetches `limit + 1` to detect a next page).
    limit: usize,
}

/// Appends the shared file-search `where` predicates for either the direct `files` branch
/// (`tsv_col = "f.name_tsv"`, `channel_col = "f.channel_id"`) or the `forwarded_files` branch
/// (`tsv_col = "ff.name_tsv"`, `channel_col = "ff.channel_id"`).
fn push_file_branch_filters(
    qb: &mut QueryBuilder<Postgres>,
    actor: &Actor,
    filter: &FileFilter<'_>,
    tsv_col: &str,
    channel_col: &str,
    has_positive: bool,
) {
    let query = filter.query;
    push_readable_channel(qb, actor, "c");
    if has_positive {
        qb.push(" and ")
            .push(tsv_col)
            .push(" @@ search_build_file_query(")
            .push_bind(query.words.clone())
            .push(", ")
            .push_bind(query.phrases.clone())
            .push(")");
    }
    if !query.excluded.is_empty() {
        qb.push(" and not coalesce(")
            .push(tsv_col)
            .push(" @@ search_build_file_excluded(")
            .push_bind(query.excluded.clone())
            .push("), false)");
    }
    if let Some(authors) = filter.authors {
        qb.push(" and f.uploaded_by = any(").push_bind(authors.to_vec()).push(")");
    }
    if let Some(channels) = filter.channels {
        qb.push(" and ").push(channel_col).push(" = any(").push_bind(channels.to_vec()).push(")");
    }
    if let Some(since) = filter.window.since {
        qb.push(" and f.created_at >= ").push_bind(jiff_sqlx::Timestamp::from(since));
    }
    if let Some(until) = filter.window.until {
        qb.push(" and f.created_at < ").push_bind(jiff_sqlx::Timestamp::from(until));
    }
    push_message_property_filters(qb, query, false);
}

/// Runs the ranked or chronological shared-file search query across direct shares and forwarded
/// file snapshots with channel and message deletion checks enforced in SQL. Each file appears at
/// most once even when the caller can read both the original channel and a forwarded copy.
async fn find_file_ids(db: &mut PgConnection, actor: &Actor, filter: &FileFilter<'_>) -> Result<Vec<FileMatchRow>> {
    let query = filter.query;
    let has_positive = !query.words.is_empty() || !query.phrases.is_empty();
    let fetch = i64::try_from(filter.limit + 1).unwrap_or(i64::from(MAX_PAGE) + 1);
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("with matched as ((");

    if has_positive && filter.sort == Sort::Relevance {
        // Ranked text search: both branches hit their GIN indexes on `name_tsv`, then `deduped`
        // keeps the highest-ranked match per file before applying the `(rank, id)` cursor so a
        // file returned on an earlier page can never reappear on a later page.
        qb.push("select f.id, f.channel_id, f.message_id, m.thread_id, m.seq, f.name, ts_rank_cd(f.name_tsv, search_build_file_query(")
            .push_bind(query.words.clone())
            .push(", ")
            .push_bind(query.phrases.clone())
            .push(
                "))::real as rank, 0::smallint as source_rank \
                   from files f \
                   join messages m on m.id = f.message_id \
                   join channels c on c.id = f.channel_id \
                  where f.workspace_id = ",
            )
            .push_bind(actor.workspace)
            .push(
                " and f.channel_id is not null and f.message_id is not null and m.deleted_at is null \
                  and not exists (select 1 from workspaces w where w.id = f.workspace_id and w.icon_file_id = f.id) and ",
            );
        push_file_branch_filters(&mut qb, actor, filter, "f.name_tsv", "f.channel_id", true);
        qb.push(
            ") union all (select ff.file_id as id, ff.channel_id, ff.message_id, m.thread_id, m.seq, ff.name, \
                ts_rank_cd(ff.name_tsv, search_build_file_query(",
        )
        .push_bind(query.words.clone())
        .push(", ")
        .push_bind(query.phrases.clone())
        .push(
            "))::real as rank, 1::smallint as source_rank \
               from forwarded_files ff \
               join files f on f.id = ff.file_id \
               join messages m on m.id = ff.message_id \
               join channels c on c.id = ff.channel_id \
              where ff.workspace_id = ",
        )
        .push_bind(actor.workspace)
        .push(
            " and m.deleted_at is null \
              and not exists (select 1 from workspaces w where w.id = f.workspace_id and w.icon_file_id = f.id) and ",
        );
        push_file_branch_filters(&mut qb, actor, filter, "ff.name_tsv", "ff.channel_id", true);
        qb.push(
            ")), deduped as ( \
                 select distinct on (id) id, channel_id, message_id, thread_id, seq, name, rank \
                   from matched \
                  order by id, rank desc, source_rank asc, message_id desc \
             ) select id, channel_id, message_id, thread_id, seq, name, rank from deduped",
        );
        if let Some(FileCursor::Relevance { rank, id }) = filter.cursor {
            qb.push(" where (rank, id) < (").push_bind(rank).push(", ").push_bind(id).push(")");
        }
        qb.push(" order by rank desc, id desc limit ").push_bind(fetch);
    } else {
        // Chronological search (or relevance with no text terms, where rank is always 0): push
        // `id < cursor` and `limit` into each indexed branch so large workspaces stay bounded.
        let cursor_id = match filter.cursor {
            Some(FileCursor::Newest { id } | FileCursor::Relevance { id, .. }) => Some(id),
            None => None,
        };
        qb.push(
            "select f.id, f.channel_id, f.message_id, m.thread_id, m.seq, f.name, 0::real as rank, 0::smallint as source_rank \
               from files f \
               join messages m on m.id = f.message_id \
               join channels c on c.id = f.channel_id \
              where f.workspace_id = ",
        )
        .push_bind(actor.workspace)
        .push(
            " and f.channel_id is not null and f.message_id is not null and m.deleted_at is null \
              and not exists (select 1 from workspaces w where w.id = f.workspace_id and w.icon_file_id = f.id) and ",
        );
        push_file_branch_filters(&mut qb, actor, filter, "f.name_tsv", "f.channel_id", has_positive);
        if let Some(id) = cursor_id {
            qb.push(" and f.id < ").push_bind(id);
        }
        qb.push(" order by f.id desc limit ").push_bind(fetch);

        qb.push(
            ") union all (select distinct on (ff.file_id) \
                ff.file_id as id, ff.channel_id, ff.message_id, m.thread_id, m.seq, ff.name, 0::real as rank, 1::smallint as source_rank \
               from forwarded_files ff \
               join files f on f.id = ff.file_id \
               join messages m on m.id = ff.message_id \
               join channels c on c.id = ff.channel_id \
              where ff.workspace_id = ",
        )
        .push_bind(actor.workspace)
        .push(
            " and m.deleted_at is null \
              and not exists (select 1 from workspaces w where w.id = f.workspace_id and w.icon_file_id = f.id) and ",
        );
        push_file_branch_filters(&mut qb, actor, filter, "ff.name_tsv", "ff.channel_id", has_positive);
        if let Some(id) = cursor_id {
            qb.push(" and ff.file_id < ").push_bind(id);
        }
        qb.push(" order by ff.file_id desc, ff.message_id desc limit ").push_bind(fetch);

        qb.push(
            ")) select distinct on (id) id, channel_id, message_id, thread_id, seq, name, rank \
                 from matched \
                order by id desc, source_rank asc, message_id desc \
                limit ",
        )
        .push_bind(fetch);
    }

    Ok(qb.build_query_as::<FileMatchRow>().fetch_all(db).await?)
}

/// Appends `has:` and `is:` predicates against the joined `messages` table `m`.
///
/// When `check_has_file` is true (`search.messages`), `has:file` checks both direct `files` and
/// `forwarded_files`; when false (`search.files`), every candidate row is already a shared file.
fn push_message_property_filters(qb: &mut QueryBuilder<Postgres>, query: &Query, check_has_file: bool) {
    for has in &query.has {
        match has {
            Has::Link => {
                qb.push(" and m.has_link");
            }
            Has::Reaction => {
                qb.push(" and exists (select 1 from reactions r where r.message_id = m.id)");
            }
            Has::File if check_has_file => {
                qb.push(
                    " and (exists (select 1 from files f where f.message_id = m.id and f.channel_id is not null) \
                           or exists (select 1 from forwarded_files ff where ff.message_id = m.id))",
                );
            }
            Has::File => {}
            Has::Emoji(emoji) => {
                qb.push(" and exists (select 1 from reactions r where r.message_id = m.id and r.emoji = ")
                    .push_bind(emoji.clone())
                    .push(")");
            }
        }
    }
    for is in &query.is {
        match is {
            Is::Thread => {
                qb.push(" and (m.thread_id is not null or m.reply_count > 0)");
            }
        }
    }
}

/// Resolves `from:` filters to member IDs. Returns `None` when no `from:` filter was given.
async fn resolve_authors(db: &mut PgConnection, actor: &Actor, filters: &[AuthorFilter]) -> Result<Option<Vec<MemberId>>> {
    if filters.is_empty() {
        return Ok(None);
    }
    let mut ids = Vec::new();
    for filter in filters {
        match filter {
            AuthorFilter::Me => ids.push(actor.member),
            AuthorFilter::Member { name } => {
                ids.extend(resolve_member_name(db, actor, name).await?);
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(Some(ids))
}

/// Resolves a display name to visible members: exact match first, then prefix match.
async fn resolve_member_name(db: &mut PgConnection, actor: &Actor, name: &str) -> Result<Vec<MemberId>> {
    let mut exact: QueryBuilder<Postgres> = QueryBuilder::new("select m.id from members m where ");
    members::push_visible_filter(&mut exact, actor, "m");
    exact.push(" and (search_fold(m.display_name) collate \"C\") = search_fold(").push_bind(name.to_owned()).push(")");
    let found: Vec<MemberId> = exact.build_query_scalar().fetch_all(&mut *db).await?;
    if !found.is_empty() {
        return Ok(found);
    }

    let mut prefix: QueryBuilder<Postgres> = QueryBuilder::new("select m.id from members m where ");
    members::push_visible_filter(&mut prefix, actor, "m");
    prefix.push(" and ");
    push_prefix_cond(&mut prefix, "m.display_name", name);
    Ok(prefix.build_query_scalar().fetch_all(db).await?)
}

/// Resolves `in:` filters to readable channel IDs. Returns `None` when no `in:` filter was given.
async fn resolve_channels(db: &mut PgConnection, actor: &Actor, filters: &[InFilter]) -> Result<Option<Vec<ChannelId>>> {
    if filters.is_empty() {
        return Ok(None);
    }
    let mut ids = Vec::new();
    for filter in filters {
        match filter {
            InFilter::Channel { name } => {
                ids.extend(resolve_channel_name(db, actor, name).await?);
            }
            InFilter::Direct { name } => {
                let targets = resolve_member_name(db, actor, name).await?;
                if targets.is_empty() {
                    continue;
                }
                let keys: Vec<String> = targets
                    .into_iter()
                    .map(|other| {
                        let mut pair = vec![actor.member, other];
                        pair.sort_unstable();
                        pair.dedup();
                        pair.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")
                    })
                    .collect();
                let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("select c.id from channels c where ");
                push_readable_channel(&mut qb, actor, "c");
                qb.push(" and c.kind = 'dm' and c.dm_key = any(").push_bind(keys).push(")");
                let dms: Vec<ChannelId> = qb.build_query_scalar().fetch_all(&mut *db).await?;
                ids.extend(dms);
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(Some(ids))
}

/// Resolves a channel name among readable public/private channels: exact match first, then prefix.
async fn resolve_channel_name(db: &mut PgConnection, actor: &Actor, name: &str) -> Result<Vec<ChannelId>> {
    let mut exact: QueryBuilder<Postgres> = QueryBuilder::new("select c.id from channels c where ");
    push_readable_channel(&mut exact, actor, "c");
    exact
        .push(" and c.kind in ('public', 'private') and (search_fold(c.name) collate \"C\") = search_fold(")
        .push_bind(name.to_owned())
        .push(")");
    let found: Vec<ChannelId> = exact.build_query_scalar().fetch_all(&mut *db).await?;
    if !found.is_empty() {
        return Ok(found);
    }

    let mut prefix: QueryBuilder<Postgres> = QueryBuilder::new("select c.id from channels c where ");
    push_readable_channel(&mut prefix, actor, "c");
    prefix.push(" and c.kind in ('public', 'private') and ");
    push_prefix_cond(&mut prefix, "c.name", name);
    Ok(prefix.build_query_scalar().fetch_all(db).await?)
}

/// Display names for mentioned members and channels, restricted to what `actor` may know about.
#[derive(Default)]
struct MentionNames {
    /// Visible member display names keyed by ID.
    members: HashMap<MemberId, String>,
    /// Readable channel names keyed by ID.
    channels: HashMap<ChannelId, String>,
    /// Workspace group handles keyed by ID (including disabled groups so old messages still render).
    groups: HashMap<GroupId, String>,
}

/// Batch-loads names for members, channels and user groups mentioned inside `messages`, omitting
/// anything `actor` isn't allowed to know about.
async fn load_mention_names<'a>(db: &mut PgConnection, actor: &Actor, messages: impl Iterator<Item = &'a Message>) -> Result<MentionNames> {
    let mut member_ids = HashSet::new();
    let mut channel_ids = HashSet::new();
    let mut group_ids = HashSet::new();
    for message in messages {
        for block in markup::parse(&message.text) {
            collect_mentions(&block, &mut member_ids, &mut channel_ids, &mut group_ids);
        }
        if let Some(forwarded) = &message.forwarded {
            for block in markup::parse(&forwarded.text) {
                collect_mentions(&block, &mut member_ids, &mut channel_ids, &mut group_ids);
            }
        }
    }
    let mut names = MentionNames::default();
    if !member_ids.is_empty() {
        let ids: Vec<MemberId> = member_ids.into_iter().collect();
        let visible = members::visible_ids(&mut *db, actor, &ids).await?;
        if !visible.is_empty() {
            let rows: Vec<(MemberId, String)> =
                sqlx::query_as("select id, display_name from members where id = any($1)").bind(visible).fetch_all(&mut *db).await?;
            names.members = rows.into_iter().collect();
        }
    }
    if !channel_ids.is_empty() {
        let ids: Vec<ChannelId> = channel_ids.into_iter().collect();
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("select c.id, c.name from channels c where ");
        push_readable_channel(&mut qb, actor, "c");
        qb.push(" and c.id = any(").push_bind(ids).push(")");
        let rows: Vec<(ChannelId, String)> = qb.build_query_as().fetch_all(&mut *db).await?;
        names.channels = rows.into_iter().collect();
    }
    if !group_ids.is_empty() {
        let ids: Vec<GroupId> = group_ids.into_iter().collect();
        let rows: Vec<(GroupId, String)> = sqlx::query_as("select id, handle from user_groups where workspace_id = $1 and id = any($2)")
            .bind(actor.workspace)
            .bind(ids)
            .fetch_all(&mut *db)
            .await?;
        names.groups = rows.into_iter().collect();
    }
    Ok(names)
}

/// Collects mentioned member, channel and group IDs from one parsed mrkdwn block, skipping code blocks.
fn collect_mentions(block: &Block, members: &mut HashSet<MemberId>, channels: &mut HashSet<ChannelId>, groups: &mut HashSet<GroupId>) {
    let inlines: Box<dyn Iterator<Item = &Inline> + '_> = match block {
        Block::Paragraph(v) | Block::Quote(v) => Box::new(v.iter()),
        Block::List(items) => Box::new(items.iter().flat_map(|item| item.content.iter())),
        Block::Code { .. } => return,
    };
    for inline in inlines {
        match inline {
            Inline::Member(id) => {
                members.insert(*id);
            }
            Inline::Channel(id) => {
                channels.insert(*id);
            }
            Inline::Group(id) => {
                groups.insert(*id);
            }
            _ => {}
        }
    }
}

/// Handles `search.quick`: ranked channels and active people for the switcher.
async fn quick(app: App, actor: Actor, req: Quick) -> Result<QuickOutput> {
    quick_inner(app, actor, req).await.map_err(map_search_error)
}

/// Inner implementation of [`quick`] so any timeout from any statement converts at the handler edge.
async fn quick_inner(app: App, actor: Actor, req: Quick) -> Result<QuickOutput> {
    if req.text.contains('\0') {
        return Err(ApiError::invalid("Search text can't contain null bytes.").into());
    }
    if req.text.chars().count() > MAX_QUERY {
        return Err(ApiError::invalid(format!("Search text can be up to {MAX_QUERY} characters.")).into());
    }
    let limit = usize::from(req.limit.unwrap_or(DEFAULT_QUICK_PAGE).clamp(1, MAX_QUICK_PAGE));
    let trimmed = req.text.trim();
    let channel_term = trimmed.strip_prefix('#').unwrap_or(trimmed).trim();
    let member_term = trimmed.strip_prefix('@').unwrap_or(trimmed).trim();
    let now = app.now();

    let mut tx = begin_search(&app).await?;
    let actor = actor.refresh(&mut tx, now).await?;
    sqlx::query("set local pg_trgm.word_similarity_threshold = 0.35").execute(&mut *tx).await?;

    let channels = quick_channels(&mut tx, &actor, channel_term, limit).await?;
    let members = quick_members(&mut tx, &actor, member_term, limit, now).await?;
    tx.commit().await?;

    Ok(QuickOutput { channels, members })
}

/// Channel row paired with whether the caller has joined it, for empty-query [`quick_channels`].
#[derive(Debug, sqlx::FromRow)]
struct QuickChannelRow {
    /// Embedded `channel_view` columns.
    #[sqlx(flatten)]
    channel: ChannelRow,
    /// Whether `actor.member` is in `channel_members`.
    joined: bool,
}

/// Channel row paired with its ranking keys so joined and unjoined branches merge in exact order.
#[derive(Debug, sqlx::FromRow)]
struct RankedChannelRow {
    /// Embedded `channel_view` columns.
    #[sqlx(flatten)]
    channel: ChannelRow,
    /// Whether `actor.member` is in `channel_members`.
    joined: bool,
    /// Match tier: `0` exact, `1` prefix, `2` word prefix, `3` trigram similarity.
    tier: i32,
    /// `word_similarity` score for tiers 2–3 when `char_len >= 3`, or `0.0` for name-ordered tiers.
    sim: f32,
    /// Accent-folded lowercase channel name for C-collation tie-breaking.
    folded: String,
}

/// Decoded [`RankedChannelRow`] ready for merging joined and unjoined channel hits.
struct RankedChannel {
    /// Decoded channel.
    channel: Channel,
    /// Whether the caller is in this channel.
    joined: bool,
    /// Match tier (`0..=3`).
    tier: i32,
    /// Similarity score (`0.0` for exact/prefix tiers so B-tree name order matches final order).
    sim: f32,
    /// Folded name matching Postgres `collate "C"`.
    folded: String,
}

impl From<RankedChannelRow> for RankedChannel {
    fn from(row: RankedChannelRow) -> Self {
        Self { channel: row.channel.into(), joined: row.joined, tier: row.tier, sim: row.sim, folded: row.folded }
    }
}

/// Finds readable non-archived public/private channels ranked by exact, prefix, word prefix and
/// `pg_trgm` similarity, with joined channels above unjoined ones within each tier.
///
/// Joined channels are queried first from `channel_members` so a joined channel late in the
/// alphabet is never pushed out by unjoined prefix matches. Unjoined public channels then run
/// tier by tier, stopping as soon as higher tiers already supply `limit` rows so common short
/// prefixes never scan lower tiers.
async fn quick_channels(db: &mut PgConnection, actor: &Actor, term: &str, limit: usize) -> Result<Vec<QuickChannel>> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::from(MAX_QUICK_PAGE));
    if term.is_empty() {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("select c.*, exists (select 1 from channel_members cm where cm.channel_id = c.id and cm.member_id = ");
        qb.push_bind(actor.member).push(") as joined from channel_view c where ");
        push_readable_channel(&mut qb, actor, "c");
        qb.push(
            " and c.kind in ('public', 'private') and not c.archived order by joined desc, search_fold(c.name) collate \"C\", c.id limit ",
        )
        .push_bind(limit_i64);
        let rows: Vec<QuickChannelRow> = qb.build_query_as().fetch_all(db).await?;
        return Ok(rows.into_iter().map(|r| QuickChannel { channel: r.channel.into(), joined: r.joined }).collect());
    }

    let char_len = term.chars().count();
    let joined = quick_channels_joined(db, actor, term, char_len, limit_i64).await?;
    if !actor.can_read_public_channels() {
        return Ok(joined.into_iter().map(|r| QuickChannel { channel: r.channel, joined: r.joined }).collect());
    }

    let joined_le = |max_tier: i32| joined.iter().filter(|r| r.tier <= max_tier).count();
    let mut unjoined: Vec<RankedChannel> = Vec::new();

    // Tier 0: unjoined exact match (B-tree point lookup).
    if let Some(need) = remaining(limit, joined_le(0)) {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("with picked as (select c.id, 0::real as sim, search_fold(c.name) as folded from channels c where ");
        push_unjoined_public_channel(&mut qb, actor);
        qb.push(" and (search_fold(c.name) collate \"C\") = search_fold(")
            .push_bind(term.to_owned())
            .push(") order by search_fold(c.name) collate \"C\", c.id limit ")
            .push_bind(need)
            .push(") select cv.*, false as joined, 0::int4 as tier, p.sim, p.folded from picked p join channel_view cv on cv.id = p.id");
        let rows: Vec<RankedChannelRow> = qb.build_query_as().fetch_all(&mut *db).await?;
        unjoined.extend(rows.into_iter().map(Into::into));
    }

    // Tier 1: unjoined prefix match (B-tree index-order scan, stopping at `need`).
    if let Some(need) = remaining(limit, joined_le(1) + unjoined.len()) {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("with picked as (select c.id, 0::real as sim, search_fold(c.name) as folded from channels c where ");
        push_unjoined_public_channel(&mut qb, actor);
        qb.push(" and ");
        push_prefix_cond(&mut qb, "c.name", term);
        qb.push(" and (search_fold(c.name) collate \"C\") <> search_fold(")
            .push_bind(term.to_owned())
            .push(") order by search_fold(c.name) collate \"C\", c.id limit ")
            .push_bind(need)
            .push(") select cv.*, false as joined, 1::int4 as tier, p.sim, p.folded from picked p join channel_view cv on cv.id = p.id");
        let rows: Vec<RankedChannelRow> = qb.build_query_as().fetch_all(&mut *db).await?;
        unjoined.extend(rows.into_iter().map(Into::into));
    }

    // Tier 2: unjoined word-prefix match (GIN trigram index, ordered by similarity when `char_len >= 3`).
    if char_len >= 2
        && let Some(need) = remaining(limit, joined_le(2) + unjoined.len())
    {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("with picked as (select c.id, ");
        if char_len >= 3 {
            qb.push("word_similarity(search_words(").push_bind(term.to_owned()).push("), search_words(c.name))::real as sim");
        } else {
            qb.push("0::real as sim");
        }
        qb.push(", search_fold(c.name) as folded from channels c where ");
        push_unjoined_public_channel(&mut qb, actor);
        qb.push(" and ");
        push_word_prefix_cond(&mut qb, "c.name", term);
        qb.push(" and not ");
        push_prefix_cond(&mut qb, "c.name", term);
        qb.push(" order by ");
        if char_len >= 3 {
            qb.push("sim desc, ");
        }
        qb.push("search_fold(c.name) collate \"C\", c.id limit ")
            .push_bind(need)
            .push(") select cv.*, false as joined, 2::int4 as tier, p.sim, p.folded from picked p join channel_view cv on cv.id = p.id");
        let rows: Vec<RankedChannelRow> = qb.build_query_as().fetch_all(&mut *db).await?;
        unjoined.extend(rows.into_iter().map(Into::into));
    }

    // Tier 3: unjoined `pg_trgm` similarity match (GIN trigram index, ordered by `word_similarity`).
    if char_len >= 3
        && let Some(need) = remaining(limit, joined_le(3) + unjoined.len())
    {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("with picked as (select c.id, word_similarity(search_words(");
        qb.push_bind(term.to_owned()).push("), search_words(c.name))::real as sim, search_fold(c.name) as folded from channels c where ");
        push_unjoined_public_channel(&mut qb, actor);
        qb.push(" and search_words(").push_bind(term.to_owned()).push(") <% search_words(c.name) and not ");
        push_prefix_cond(&mut qb, "c.name", term);
        qb.push(" and not ");
        push_word_prefix_cond(&mut qb, "c.name", term);
        qb.push(" order by sim desc, search_fold(c.name) collate \"C\", c.id limit ")
            .push_bind(need)
            .push(") select cv.*, false as joined, 3::int4 as tier, p.sim, p.folded from picked p join channel_view cv on cv.id = p.id");
        let rows: Vec<RankedChannelRow> = qb.build_query_as().fetch_all(db).await?;
        unjoined.extend(rows.into_iter().map(Into::into));
    }

    let mut all = joined;
    all.extend(unjoined);
    all.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then_with(|| b.joined.cmp(&a.joined))
            .then_with(|| b.sim.total_cmp(&a.sim))
            .then_with(|| a.folded.cmp(&b.folded))
            .then_with(|| a.channel.id.cmp(&b.channel.id))
    });
    all.truncate(limit);
    Ok(all.into_iter().map(|r| QuickChannel { channel: r.channel, joined: r.joined }).collect())
}

/// Scans only the caller's joined non-archived channels via `channel_members`, ranked across all
/// tiers so no joined match can ever be displaced by unjoined channels.
async fn quick_channels_joined(
    db: &mut PgConnection,
    actor: &Actor,
    term: &str,
    char_len: usize,
    limit: i64,
) -> Result<Vec<RankedChannel>> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "with picked as (\
           select c.id, \
                  case when (search_fold(c.name) collate \"C\") = search_fold(",
    );
    qb.push_bind(term.to_owned()).push(") then 0::int4 when ");
    push_prefix_cond(&mut qb, "c.name", term);
    qb.push(" then 1::int4");
    if char_len >= 2 {
        qb.push(" when ");
        push_word_prefix_cond(&mut qb, "c.name", term);
        qb.push(" then 2::int4");
    }
    qb.push(" else 3::int4 end as tier, ");
    if char_len >= 3 {
        qb.push("case when ");
        push_prefix_cond(&mut qb, "c.name", term);
        qb.push(" then 0::real else word_similarity(search_words(")
            .push_bind(term.to_owned())
            .push("), search_words(c.name))::real end as sim");
    } else {
        qb.push("0::real as sim");
    }
    qb.push(
        ", search_fold(c.name) as folded \
           from channel_members cm \
           join channels c on c.id = cm.channel_id \
          where cm.member_id = ",
    )
    .push_bind(actor.member)
    .push(" and c.workspace_id = ")
    .push_bind(actor.workspace)
    .push(" and c.kind in ('public', 'private') and c.archived_at is null and (");
    push_prefix_cond(&mut qb, "c.name", term);
    if char_len >= 2 {
        qb.push(" or ");
        push_word_prefix_cond(&mut qb, "c.name", term);
    }
    if char_len >= 3 {
        qb.push(" or search_words(").push_bind(term.to_owned()).push(") <% search_words(c.name)");
    }
    qb.push(") order by tier, sim desc, search_fold(c.name) collate \"C\", c.id limit ")
        .push_bind(limit)
        .push(") select cv.*, true as joined, p.tier, p.sim, p.folded from picked p join channel_view cv on cv.id = p.id");
    let rows: Vec<RankedChannelRow> = qb.build_query_as().fetch_all(db).await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Appends filters matching non-archived public channels in `actor.workspace` that `actor` hasn't joined.
fn push_unjoined_public_channel(qb: &mut QueryBuilder<Postgres>, actor: &Actor) {
    qb.push("c.workspace_id = ")
        .push_bind(actor.workspace)
        .push(" and c.kind = 'public' and c.archived_at is null and not exists (select 1 from channel_members cm where cm.channel_id = c.id and cm.member_id = ")
        .push_bind(actor.member)
        .push(")");
}

/// Returns how many more rows are needed to reach `limit`, or `None` once full.
fn remaining(limit: usize, have: usize) -> Option<i64> {
    let need = limit.saturating_sub(have);
    (need > 0).then(|| i64::try_from(need).unwrap_or(i64::from(MAX_QUICK_PAGE)))
}

/// Finds active visible members ranked by exact, prefix, word prefix and `pg_trgm` similarity.
/// Deactivated members and expired guests are omitted.
///
/// Full-member searches run tier by tier and stop once `limit` rows are filled: exact and prefix
/// tiers stream in `collate "C"` order straight from the partial B-tree indexes so common
/// two-letter prefixes return in O(log N + limit) without touching lower tiers or computing
/// `word_similarity` over thousands of rows. Word-prefix and similarity tiers only run when higher
/// tiers come up short, ordering similarity matches by `word_similarity` before `limit`.
async fn quick_members(db: &mut PgConnection, actor: &Actor, term: &str, limit: usize, now: Timestamp) -> Result<Vec<Member>> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::from(MAX_QUICK_PAGE));
    if !actor.can_read_all_members() {
        return quick_members_guest(db, actor, term, limit_i64, now).await;
    }

    if term.is_empty() {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new(concat!("select ", member_columns!(), " from members m where m.workspace_id = "));
        qb.push_bind(actor.workspace).push(" and ");
        members::push_active_filter(&mut qb, "m", now);
        qb.push(" order by search_fold(m.display_name) collate \"C\", m.id limit ").push_bind(limit_i64);
        let rows: Vec<MemberRow> = qb.build_query_as().fetch_all(db).await?;
        return Ok(rows.into_iter().map(|row| row.into_member(now)).collect());
    }

    let char_len = term.chars().count();
    let mut found: Vec<Member> = Vec::with_capacity(limit);
    let mut seen: Vec<MemberId> = Vec::with_capacity(limit);

    // Tier 0: exact match on `display_name` or `full_name` (two B-tree point lookups).
    {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "with exact as (\
               (select m.id from members m where m.workspace_id = ",
        );
        qb.push_bind(actor.workspace).push(" and ");
        members::push_active_filter(&mut qb, "m", now);
        qb.push(" and (search_fold(m.display_name) collate \"C\") = search_fold(")
            .push_bind(term.to_owned())
            .push(")) union (select m.id from members m where m.workspace_id = ")
            .push_bind(actor.workspace)
            .push(" and ");
        members::push_active_filter(&mut qb, "m", now);
        qb.push(" and (search_fold(m.full_name) collate \"C\") = search_fold(")
            .push_bind(term.to_owned())
            .push(concat!(
                "))) select ",
                member_columns!("m."),
                " from exact e join members m on m.id = e.id order by search_fold(m.display_name) collate \"C\", m.id limit "
            ))
            .push_bind(limit_i64);
        append_members(qb.build_query_as().fetch_all(&mut *db).await?, now, &mut found, &mut seen);
    }

    // Tier 1a: `display_name` prefix in B-tree index order.
    if let Some(need) = remaining(limit, found.len()) {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new(concat!("select ", member_columns!(), " from members m where m.workspace_id = "));
        qb.push_bind(actor.workspace).push(" and ");
        members::push_active_filter(&mut qb, "m", now);
        qb.push(" and ");
        push_prefix_cond(&mut qb, "display_name", term);
        push_not_seen(&mut qb, "id", &seen);
        qb.push(" order by search_fold(display_name) collate \"C\", id limit ").push_bind(need);
        append_members(qb.build_query_as().fetch_all(&mut *db).await?, now, &mut found, &mut seen);
    }

    // Tier 1b: `full_name` prefix in B-tree index order.
    if let Some(need) = remaining(limit, found.len()) {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new(concat!("select ", member_columns!(), " from members m where m.workspace_id = "));
        qb.push_bind(actor.workspace).push(" and ");
        members::push_active_filter(&mut qb, "m", now);
        qb.push(" and ");
        push_prefix_cond(&mut qb, "full_name", term);
        push_not_seen(&mut qb, "id", &seen);
        qb.push(" order by search_fold(full_name) collate \"C\", id limit ").push_bind(need);
        append_members(qb.build_query_as().fetch_all(&mut *db).await?, now, &mut found, &mut seen);
    }

    // Tier 2: word prefix via `members_workspace_quick_trgm` (ordered by similarity when `char_len >= 3`).
    if char_len >= 2
        && let Some(need) = remaining(limit, found.len())
    {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new(concat!("select ", member_columns!(), " from members m where m.workspace_id = "));
        qb.push_bind(actor.workspace).push(" and ");
        members::push_active_filter(&mut qb, "m", now);
        qb.push(" and ");
        push_word_prefix_cond(&mut qb, "display_name || ' ' || full_name", term);
        push_not_seen(&mut qb, "id", &seen);
        qb.push(" order by ");
        if char_len >= 3 {
            qb.push("word_similarity(search_words(")
                .push_bind(term.to_owned())
                .push("), search_words(display_name || ' ' || full_name)) desc, ");
        }
        qb.push("search_fold(display_name) collate \"C\", id limit ").push_bind(need);
        append_members(qb.build_query_as().fetch_all(&mut *db).await?, now, &mut found, &mut seen);
    }

    // Tier 3: `pg_trgm` similarity via `members_workspace_quick_trgm`, ordered by `word_similarity`.
    if char_len >= 3
        && let Some(need) = remaining(limit, found.len())
    {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new(concat!("select ", member_columns!(), " from members m where m.workspace_id = "));
        qb.push_bind(actor.workspace).push(" and ");
        members::push_active_filter(&mut qb, "m", now);
        qb.push(" and search_words(").push_bind(term.to_owned()).push(") <% search_words(display_name || ' ' || full_name)");
        push_not_seen(&mut qb, "id", &seen);
        qb.push(" order by word_similarity(search_words(")
            .push_bind(term.to_owned())
            .push("), search_words(display_name || ' ' || full_name)) desc, search_fold(display_name) collate \"C\", id limit ")
            .push_bind(need);
        append_members(qb.build_query_as().fetch_all(db).await?, now, &mut found, &mut seen);
    }

    Ok(found)
}

/// Converts fetched [`MemberRow`]s into [`Member`]s and records their IDs in `seen`.
fn append_members(rows: Vec<MemberRow>, now: Timestamp, out: &mut Vec<Member>, seen: &mut Vec<MemberId>) {
    for row in rows {
        let member = row.into_member(now);
        seen.push(member.id);
        out.push(member);
    }
}

/// Excludes member IDs already selected by an earlier tier.
fn push_not_seen(qb: &mut QueryBuilder<Postgres>, col: &'static str, seen: &[MemberId]) {
    if !seen.is_empty() {
        qb.push(" and not (").push(col).push(" = any(").push_bind(seen.to_vec()).push("))");
    }
}

/// Guest variant of [`quick_members`], using [`members::push_visible_filter`] so guests only see
/// active members they share a channel with (plus themselves).
async fn quick_members_guest(db: &mut PgConnection, actor: &Actor, term: &str, limit: i64, now: Timestamp) -> Result<Vec<Member>> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(concat!("select ", member_columns!("m."), " from members m where "));
    members::push_visible_filter(&mut qb, actor, "m");
    qb.push(" and ");
    members::push_active_filter(&mut qb, "m", now);

    if term.is_empty() {
        qb.push(" order by search_fold(m.display_name) collate \"C\", m.id limit ").push_bind(limit);
    } else {
        let char_len = term.chars().count();
        qb.push(" and (");
        push_prefix_cond(&mut qb, "m.display_name", term);
        qb.push(" or ");
        push_prefix_cond(&mut qb, "m.full_name", term);
        if char_len >= 2 {
            qb.push(" or ");
            push_word_prefix_cond(&mut qb, "m.display_name || ' ' || m.full_name", term);
        }
        if char_len >= 3 {
            qb.push(" or search_words(").push_bind(term.to_owned()).push(") <% search_words(m.display_name || ' ' || m.full_name)");
        }
        qb.push(") order by case when (search_fold(m.display_name) collate \"C\") = search_fold(")
            .push_bind(term.to_owned())
            .push(") or (search_fold(m.full_name) collate \"C\") = search_fold(")
            .push_bind(term.to_owned())
            .push(") then 0 when ");
        push_prefix_cond(&mut qb, "m.display_name", term);
        qb.push(" then 1 when ");
        push_prefix_cond(&mut qb, "m.full_name", term);
        qb.push(" then 2");
        if char_len >= 2 {
            qb.push(" when ");
            push_word_prefix_cond(&mut qb, "m.display_name || ' ' || m.full_name", term);
            qb.push(" then 3");
        }
        qb.push(" else 4 end");
        if char_len >= 3 {
            qb.push(", case when ");
            push_prefix_cond(&mut qb, "m.display_name", term);
            qb.push(" or ");
            push_prefix_cond(&mut qb, "m.full_name", term);
            qb.push(" then 0::real else word_similarity(search_words(")
                .push_bind(term.to_owned())
                .push("), search_words(m.display_name || ' ' || m.full_name))::real end desc");
        }
        qb.push(", search_fold(m.display_name) collate \"C\", m.id limit ").push_bind(limit);
    }

    let rows: Vec<MemberRow> = qb.build_query_as().fetch_all(db).await?;
    Ok(rows.into_iter().map(|row| row.into_member(now)).collect())
}

/// Appends a C-collation prefix range condition on `search_fold(expr)` for B-tree index scans.
fn push_prefix_cond(qb: &mut QueryBuilder<Postgres>, expr: &'static str, term: &str) {
    qb.push("((search_fold(")
        .push(expr)
        .push(") collate \"C\") >= search_fold(")
        .push_bind(term.to_owned())
        .push(") and (search_fold(")
        .push(expr)
        .push(") collate \"C\") < search_prefix_upper(search_fold(")
        .push_bind(term.to_owned())
        .push(")))");
}

/// Appends a word-prefix `like` condition on `search_words(expr)` with SQL wildcards escaped.
fn push_word_prefix_cond(qb: &mut QueryBuilder<Postgres>, expr: &'static str, term: &str) {
    qb.push("search_words(")
        .push(expr)
        .push(") like '% ' || replace(replace(replace(search_words(")
        .push_bind(term.to_owned())
        .push("), '\\', '\\\\'), '%', '\\%'), '_', '\\_') || '%'");
}

/// One folded word token inside plain text, with its original UTF-8 byte span.
struct Token {
    /// First byte of the token in the original plain string, inclusive.
    start: usize,
    /// Last byte of the token in the original plain string, exclusive.
    end: usize,
    /// Lowercased, accent-folded token text.
    folded: String,
}

/// Builds a plain-text excerpt around the first match, marking matching words and phrases with
/// sorted, non-overlapping UTF-8 byte ranges on character boundaries.
fn build_excerpt(plain: &str, words: &[String], phrases: &[String]) -> Excerpt {
    let tokens = tokenize(plain);
    let query_words: Vec<String> = words.iter().flat_map(|w| tokenize(w)).map(|t| t.folded).collect();
    let query_phrases: Vec<Vec<String>> =
        phrases.iter().map(|p| tokenize(p).into_iter().map(|t| t.folded).collect::<Vec<_>>()).filter(|p| !p.is_empty()).collect();

    let mut spans: Vec<(usize, usize)> = Vec::new();
    for token in &tokens {
        if query_words.iter().any(|w| token.folded.starts_with(w)) {
            spans.push((token.start, token.end));
        }
    }
    for phrase in &query_phrases {
        if phrase.len() > tokens.len() {
            continue;
        }
        for window in tokens.windows(phrase.len()) {
            if window.iter().zip(phrase).all(|(t, p)| t.folded == *p) {
                spans.push((window[0].start, window[phrase.len() - 1].end));
            }
        }
    }

    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }

    window_excerpt(plain, &merged)
}

/// Cuts `plain` to a readable window around the first highlight and adjusts byte offsets.
fn window_excerpt(plain: &str, spans: &[(usize, usize)]) -> Excerpt {
    if plain.chars().count() <= EXCERPT_CHARS {
        let highlights = spans.iter().map(|&(start, end)| Highlight { start, end }).collect();
        return Excerpt { text: plain.to_owned(), highlights };
    }

    let anchor = spans.first().map_or(0, |&(start, _)| start);
    let mut win_start = step_back_chars(plain, anchor, EXCERPT_LEAD);
    if win_start > 0 {
        win_start = snap_word_start(plain, win_start, anchor);
    }

    let min_end = spans.first().map_or(win_start, |&(_, end)| end);
    let mut win_end = step_forward_chars(plain, win_start, EXCERPT_CHARS).max(min_end);
    if win_end < plain.len() {
        win_end = snap_word_end(plain, win_end, min_end);
    }

    let mut text = String::new();
    let prefix_len = if win_start > 0 {
        text.push('…');
        '…'.len_utf8()
    } else {
        0
    };
    text.push_str(&plain[win_start..win_end]);
    if win_end < plain.len() {
        text.push('…');
    }

    let highlights = spans
        .iter()
        .filter(|&&(start, end)| start >= win_start && end <= win_end)
        .map(|&(start, end)| Highlight { start: prefix_len + (start - win_start), end: prefix_len + (end - win_start) })
        .collect();
    Excerpt { text, highlights }
}

/// Moves `count` Unicode scalar values backward from `byte_pos`, returning a valid char boundary.
fn step_back_chars(s: &str, byte_pos: usize, count: usize) -> usize {
    s[..byte_pos].char_indices().rev().nth(count.saturating_sub(1)).map_or(0, |(i, _)| i)
}

/// Moves `count` Unicode scalar values forward from `byte_pos`, returning a valid char boundary.
fn step_forward_chars(s: &str, byte_pos: usize, count: usize) -> usize {
    s[byte_pos..].char_indices().nth(count).map_or(s.len(), |(i, _)| byte_pos + i)
}

/// Advances a window start past a partial leading word without crossing `limit`.
fn snap_word_start(s: &str, pos: usize, limit: usize) -> usize {
    s[pos..limit].find(char::is_whitespace).map_or(pos, |off| {
        let after = pos + off;
        let trimmed = s[after..].trim_start();
        let next = s.len() - trimmed.len();
        if next <= limit { next } else { pos }
    })
}

/// Pulls a window end back to a whitespace boundary without cutting into `min_end`.
fn snap_word_end(s: &str, pos: usize, min_end: usize) -> usize {
    s[min_end..pos].rfind(char::is_whitespace).map_or(pos, |off| min_end + off)
}

/// Splits plain text into accent-folded lowercase word tokens with UTF-8 byte spans.
fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    let mut folded = String::new();

    for (i, c) in text.char_indices() {
        let combining = ('\u{0300}'..='\u{036F}').contains(&c);
        if c.is_alphanumeric() || (combining && start.is_some()) {
            if start.is_none() {
                start = Some(i);
            }
            if !combining {
                push_folded(c, &mut folded);
            }
        } else if let Some(s) = start.take()
            && !folded.is_empty()
        {
            tokens.push(Token { start: s, end: i, folded: std::mem::take(&mut folded) });
        }
    }
    if let Some(s) = start
        && !folded.is_empty()
    {
        tokens.push(Token { start: s, end: text.len(), folded });
    }
    tokens
}

/// Folds case and common Latin/Greek diacritics to match Postgres's `unaccent` + `simple`.
fn push_folded(c: char, out: &mut String) {
    for lower in c.to_lowercase() {
        if let Some(base) = strip_accent(lower) {
            out.push_str(base);
        } else {
            out.push(lower);
        }
    }
}

/// Maps common precomposed accented Latin and Greek lowercase characters to their unaccented bases.
fn strip_accent(c: char) -> Option<&'static str> {
    Some(match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' => "t",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        'ά' => "α",
        'έ' => "ε",
        'ή' => "η",
        'ί' | 'ϊ' | 'ΐ' => "ι",
        'ό' => "ο",
        'ύ' | 'ϋ' | 'ΰ' => "υ",
        'ώ' => "ω",
        _ => return None,
    })
}

/// Unit tests for search excerpts, highlighting and pagination cursors.
#[cfg(test)]
mod tests {
    use super::*;

    /// Accented Latin, prefixes, ordered phrases and non-Latin scripts highlight on UTF-8 boundaries.
    #[test]
    fn highlights_accents_prefixes_phrases_and_non_latin_on_char_boundaries() {
        let ex =
            build_excerpt("🚀 Café deploying 東京タワー привет мир", &["cafe".into(), "dep".into(), "東京".into(), "прив".into()], &[]);
        let pieces: Vec<&str> = ex.highlights.iter().map(|h| &ex.text[h.start..h.end]).collect();
        assert_eq!(pieces, ["Café", "deploying", "東京タワー", "привет"]);

        let ex = build_excerpt("the quick brown fox jumps over the quick red fox", &[], &["quick brown".into()]);
        let pieces: Vec<&str> = ex.highlights.iter().map(|h| &ex.text[h.start..h.end]).collect();
        assert_eq!(pieces, ["quick brown"]);

        let ex = build_excerpt("report_v2.pdf", &["report_v2.pdf".into()], &[]);
        let pieces: Vec<&str> = ex.highlights.iter().map(|h| &ex.text[h.start..h.end]).collect();
        assert_eq!(pieces, ["report", "v2", "pdf"]);

        let ex = build_excerpt("Q1_budget-final-2026.pdf", &["budget-final".into()], &[]);
        let pieces: Vec<&str> = ex.highlights.iter().map(|h| &ex.text[h.start..h.end]).collect();
        assert_eq!(pieces, ["budget", "final"]);

        let ex = build_excerpt("Q1_budget-final-2026.pdf", &[], &["budget-final 2026".into()]);
        let pieces: Vec<&str> = ex.highlights.iter().map(|h| &ex.text[h.start..h.end]).collect();
        assert_eq!(pieces, ["budget-final-2026"]);
    }

    /// Long plain text windows around the first match with ellipses and shifted highlight ranges.
    #[test]
    fn long_excerpts_window_around_the_match_cleanly() {
        let text = format!("{} needle {}", "alpha ".repeat(50), "omega ".repeat(50));
        let ex = build_excerpt(&text, &["needle".into()], &[]);
        assert!(ex.text.starts_with('…') && ex.text.ends_with('…'));
        assert!(ex.text.chars().count() <= EXCERPT_CHARS + 10);
        assert_eq!(ex.highlights.len(), 1);
        let h = ex.highlights[0];
        assert_eq!(&ex.text[h.start..h.end], "needle");
    }

    /// Message and file cursors preserve exact rank bits and reject wrong sorts or invalid inputs.
    #[test]
    fn cursors_round_trip_and_reject_tampering() {
        let rel = MessageCursor::Relevance { rank: 0.1234567, seq: EventSeq(42) }.encode();
        match MessageCursor::decode(&rel, Sort::Relevance).unwrap() {
            MessageCursor::Relevance { rank, seq } => {
                assert_eq!(rank.to_bits(), 0.1234567_f32.to_bits());
                assert_eq!(seq, EventSeq(42));
            }
            MessageCursor::Newest { .. } => panic!("expected relevance cursor"),
        }
        assert!(MessageCursor::decode(&rel, Sort::Newest).is_err());
        assert!(MessageCursor::decode("not-valid", Sort::Newest).is_err());
        let nan = URL_SAFE_NO_PAD.encode(format!("r:{:08x}:1", f32::NAN.to_bits()));
        assert!(MessageCursor::decode(&nan, Sort::Relevance).is_err());

        let fid = FileId::new();
        let frel = FileCursor::Relevance { rank: 0.5, id: fid }.encode();
        match FileCursor::decode(&frel, Sort::Relevance).unwrap() {
            FileCursor::Relevance { rank, id } => {
                assert_eq!(rank.to_bits(), 0.5_f32.to_bits());
                assert_eq!(id, fid);
            }
            FileCursor::Newest { .. } => panic!("expected file relevance cursor"),
        }
        assert!(FileCursor::decode(&frel, Sort::Newest).is_err());
        assert!(FileCursor::decode(&rel, Sort::Relevance).is_err());
    }
}
