//! Compares a live device with a fresh boot after out-of-order HTTP deliveries.
//!
//! Set `RIVET_SYNC_SEEDS=17` in CI to replay one seed, or use a comma-separated list for more.

use jiff::Timestamp;
use rand::rngs::StdRng;
use rand::seq::IndexedRandom as _;
use rand::{RngExt as _, SeedableRng as _};
use rivet_client::{Api, Item, Store, Timeline, Update, gateway};
use rivet_core::channel::{self, Join, Leave, MarkRead, OpenDirect};
use rivet_core::message::{Anchor, Delete, Edit, History, HistoryOutput, MAX_PAGE, Message, Post, React};
use rivet_core::workspace::Boot;
use rivet_core::{ChannelId, ErrorCode, EventSeq, MessageId};
use rivet_server::app::AppOptions;
use rivet_server::limits::LimitRules;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{accounts, drive_until, serve_with, workspace};

/// One channel timeline or one thread in it.
type View = (ChannelId, Option<MessageId>);

/// HTTP answers can overtake each other and any number of gateway events.
enum Answer {
    /// A snapshot taken when the request ran.
    Page(History, HistoryOutput),
    /// Confirmation of an optimistic send.
    Sent(Uuid, Message),
}

/// One independent run. Only Ada's device is under test.
struct Run {
    /// All scheduling, action and payload choices come from here.
    rng: StdRng,
    /// Ada and Bob, in that order.
    people: [Api; 2],
    /// Ada's live copy.
    live: Store,
    /// Gateway events stay in receive order.
    updates: mpsc::Receiver<Update>,
    /// HTTP requests whose responses haven't reached the device.
    held: Vec<Answer>,
    /// Requested pages, including those for channels that may have gone away.
    views: Vec<View>,
    /// Differences found at intermediate and final comparisons.
    errors: Vec<String>,
}

/// Selects the public accessor for this kind of history.
fn timeline(store: &Store, (channel, thread): View) -> Option<&Timeline> {
    match thread {
        Some(root) => store.thread(root),
        None => store.timeline(channel),
    }
}

/// Reads one page at a time so filling a gap cannot silently refresh older rows.
async fn load(api: &Api, store: &mut Store, (channel, thread): View, from: Anchor) {
    let request = History { channel, thread, from, limit: MAX_PAGE };
    let page = api.call(request.clone()).await.unwrap();
    assert!(store.add_page(request, page), "store rejected a fresh page");
}

/// Follows the advertised bounds, starting afresh if the store discarded the page.
async fn complete(api: &Api, store: &mut Store, view: View) {
    // Even the burst fits in two pages. Bound retries if the cursor gets stuck.
    for _ in 0..5 {
        let from = match timeline(store, view) {
            Some(t) if t.more_after() => t.newest_seq().map_or(Anchor::Latest, Anchor::After),
            Some(t) if t.more_before() => t.oldest_seq().map_or(Anchor::Latest, Anchor::Before),
            Some(_) => return,
            None => Anchor::Latest,
        };
        load(api, store, view, from).await;
    }
    panic!("History did not converge for {view:?}");
}

impl Run {
    /// Generates a numeric body, optionally calling for Ada.
    fn text(&mut self, mention: bool) -> String {
        let n = self.rng.random::<u64>();
        if mention { format!("{n} <@{}>", self.live.me().id) } else { n.to_string() }
    }

    /// Queues Ada's successful answers and discards failed sends after marking them failed.
    async fn post(&mut self, who: usize, (channel, thread): View, broadcast: bool, mention: bool) -> Result<Message, ErrorCode> {
        let nonce = Uuid::from_u128(self.rng.random());
        let request = Post {
            channel,
            thread,
            broadcast,
            text: self.text(mention),
            nonce,
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        };
        if who == 0 {
            self.live.post_started(&request, Timestamp::UNIX_EPOCH);
        }
        let result = self.people[who].call(request).await;
        if who == 0 {
            match &result {
                Ok(message) => self.held.push(Answer::Sent(nonce, message.clone())),
                Err(error) => {
                    self.live.post_failed(nonce, error.clone());
                    self.live.post_discarded(nonce);
                }
            }
        }
        result.map_err(|error| error.code)
    }

    /// Takes a real snapshot now and queues its delivery.
    async fn page(&mut self, view: View) {
        let (channel, thread) = view;
        let request = History { channel, thread, from: Anchor::Latest, limit: MAX_PAGE };
        let page = self.people[0].call(request.clone()).await.unwrap();
        eprintln!("request {view:?} at {}", page.seq);
        self.held.push(Answer::Page(request, page));
        if !self.views.contains(&view) {
            self.views.push(view);
        }
    }

    /// Delivers one randomly chosen answer.
    fn deliver(&mut self) {
        let i = self.rng.random_range(0..self.held.len());
        match self.held.swap_remove(i) {
            Answer::Page(request, page) => {
                eprintln!("deliver {:?} at {}", (request.channel, request.thread), page.seq);
                self.live.add_page(request, page);
            }
            Answer::Sent(nonce, message) => {
                eprintln!("confirm {}", message.seq);
                self.live.post_finished(nonce, message);
            }
        }
    }

    /// Stops at a known visible event, independent of how quickly the socket was drained.
    async fn advance(&mut self, through: EventSeq) {
        if self.live.seq() < through {
            eprintln!("gateway through {through}");
            drive_until(&mut self.updates, &mut self.live, Timestamp::UNIX_EPOCH, |s, _| s.seq() >= through).await;
        }
    }

    /// Checks for transient rollback before the ordered stream can repair it.
    async fn overlapping_reads(&mut self, channel: ChannelId) -> Message {
        let view = (channel, None);
        let mention = self.rng.random();
        let first = self.post(1, view, false, mention).await.unwrap();
        eprintln!("Bob posts {} with mention={mention}, then toggles it", first.seq);
        self.page(view).await;
        let edit = Edit { message: first.id, text: self.text(!mention), blocks: None };
        let edited = self.people[1].call(edit).await.unwrap();
        self.page(view).await;
        while !self.held.is_empty() {
            if self.rng.random() {
                self.advance(first.seq).await;
            }
            self.deliver();
        }
        if let Some(t) = timeline(&self.live, view)
            && !t.more_after()
            && !t.items().contains(&Item::Message(edited.clone()))
        {
            self.errors.push(format!("latest page lost edit to {} before catch-up", first.seq));
        }
        edited
    }

    /// Delays a page and a post confirmation beyond the store's event replay window.
    async fn burst(&mut self, general: ChannelId, dm: ChannelId, other: ChannelId) {
        let (edited, deleted) = if self.rng.random() { (general, dm) } else { (dm, general) };
        let root = self.post(1, (other, None), false, false).await.unwrap();
        let old = self.post(1, (edited, None), false, false).await.unwrap();
        self.page((edited, None)).await;
        let edit = Edit { message: old.id, text: self.text(false), blocks: None };
        self.people[1].call(edit).await.unwrap();
        let sent = self.post(0, (deleted, None), false, false).await.unwrap();
        self.people[0].call(Delete { message: sent.id }).await.unwrap();
        let count = self.rng.random_range(257..=265);
        eprintln!("edit {} in {edited}, delete own {} in {deleted}, Bob sends {count} replies to {}", old.seq, sent.seq, root.seq);
        // Each reply also updates its root, so this produces more than 512 message events.
        for i in 1..=count {
            let reply = self.post(1, (other, Some(root.id)), false, false).await.unwrap();
            if i % 64 == 0 || i == count {
                self.advance(reply.seq).await;
            }
        }
        // The live device and the fresh one must both fetch the older replies.
        self.page((other, Some(root.id))).await;
    }

    /// Chooses targets from successful posts, including threads that no longer accept replies.
    async fn actions(&mut self, general: ChannelId, dm: ChannelId) {
        let first = self.overlapping_reads(general).await;
        let mut messages = vec![first];
        let mut channels = vec![general, dm];
        for step in 0..40 {
            let who = self.rng.random_range(0..2);
            let channel = *channels.choose(&mut self.rng).unwrap();
            let index = self.rng.random_range(..messages.len());
            let target = &messages[index];
            let message = target.id;
            let author = usize::from(target.author != self.live.me().id);
            let root = target.thread.unwrap_or(message);
            let view = (target.channel, Some(root));
            let mention = self.rng.random();
            match self.rng.random_range(0..12) {
                0 if channels.len() == 2 => {
                    let create = channel::Create { name: format!("side-{step}"), purpose: String::new(), private: false };
                    let side = self.people[1].call(create).await.unwrap().channel.id;
                    eprintln!("join {side}");
                    self.people[0].call(Join { channel: side }).await.unwrap();
                    channels.push(side);
                    self.page((side, None)).await;
                }
                0 => {
                    let side = channels.pop().unwrap();
                    self.page((side, None)).await;
                    if self.rng.random() {
                        eprintln!("leave {side}");
                        self.people[0].call(Leave { channel: side }).await.unwrap();
                    } else {
                        eprintln!("delete channel {side}");
                        self.people[0].call(channel::Delete { channel: side }).await.unwrap();
                    }
                    messages.retain(|m| m.channel != side);
                }
                1 => self.page((channel, None)).await,
                2 => self.page(view).await,
                3 => {
                    eprintln!("read {} through {}", target.channel, target.seq);
                    self.people[0].call(MarkRead { channel: target.channel, seq: target.seq }).await.unwrap();
                }
                4 if !target.deleted => {
                    eprintln!("delete {}", target.seq);
                    self.people[author].call(Delete { message }).await.unwrap();
                    messages[index].deleted = true;
                }
                5 | 6 if !target.deleted => {
                    let add = !target.text.contains("<@");
                    eprintln!("edit {} mention={add}", target.seq);
                    let edit = Edit { message, text: self.text(add), blocks: None };
                    messages[index] = self.people[author].call(edit).await.unwrap();
                }
                7 if !target.deleted => {
                    let on = self.rng.random_bool(0.75);
                    eprintln!("{who} react to {} on={on}", target.seq);
                    self.people[who].call(React { message, emoji: "wave".into(), on }).await.unwrap();
                }
                8 | 9 => {
                    let broadcast = self.rng.random();
                    if !self.views.contains(&view) {
                        self.page(view).await;
                    }
                    // A deleted root stays in the channel only while a reply survives.
                    // The post's summary predates later replies and deletions, so check the rows.
                    let visible = messages.iter().any(|m| !m.deleted && (m.id == root || m.thread == Some(root)));
                    eprintln!("{who} reply to {root} broadcast={broadcast} mention={mention} visible={visible}");
                    let result = self.post(who, view, broadcast, mention).await;
                    if visible {
                        let reply = result.unwrap();
                        eprintln!("posted reply {}", reply.seq);
                        messages.push(reply);
                    } else {
                        assert_eq!(result.map(|_| ()), Err(ErrorCode::NotFound), "reply to hidden root {root}");
                    }
                }
                _ => {
                    let post = self.post(who, (channel, None), false, mention).await.unwrap();
                    eprintln!("{who} post {} in {channel} mention={mention}", post.seq);
                    messages.push(post);
                }
            }
            if self.rng.random_bool(0.3) {
                self.advance(messages.last().unwrap().seq).await;
            }
            if !self.held.is_empty() && self.rng.random_bool(0.4) {
                self.deliver();
            }
        }
    }

    /// Compares complete server rows without printing their text on failure.
    async fn compare(&mut self, mut fresh: Store) {
        assert_eq!(self.live.seq(), fresh.seq());
        for entry in fresh.channels() {
            let id = entry.channel.id;
            let Some(live) = self.live.channel(id) else {
                self.errors.push(format!("missing channel {id}"));
                continue;
            };
            if live.channel != entry.channel {
                self.errors.push(format!("metadata differs for channel {id}"));
            }
            if live.membership != entry.membership || self.live.unread(id) != fresh.unread(id) {
                self.errors.push(format!("channel {id} live {:?}, fresh {:?}", live.membership, entry.membership));
            }
        }
        if self.live.channels().len() != fresh.channels().len() || self.live.total_mentions() != fresh.total_mentions() {
            self.errors.push("channel count or total mentions differ".into());
        }
        for &view in &self.views {
            if fresh.channel(view.0).is_none() {
                if timeline(&self.live, view).is_some() {
                    self.errors.push(format!("retained history after leaving or deleting {view:?}"));
                }
                continue;
            }
            complete(&self.people[0], &mut self.live, view).await;
            complete(&self.people[0], &mut fresh, view).await;
            let actual = timeline(&self.live, view).unwrap().items();
            let expected = timeline(&fresh, view).unwrap().items();
            if actual != expected {
                let index = actual.iter().zip(expected).take_while(|(a, b)| a == b).count();
                let difference = match (actual.get(index), expected.get(index)) {
                    (Some(Item::Message(a)), Some(Item::Message(b))) if a.id == b.id => format!(
                        "message {} changed (text={}, reactions={}, deleted={}, replies={})",
                        a.seq,
                        a.text != b.text,
                        a.reactions != b.reactions,
                        a.deleted != b.deleted,
                        a.replies != b.replies
                    ),
                    (a, b) => format!("live {}, fresh {}", position(a), position(b)),
                };
                self.errors.push(format!("history {view:?} differs at {index}, {difference}"));
            }
        }
    }
}

/// Identifies a row without disclosing its contents.
fn position(item: Option<&Item>) -> String {
    match item {
        Some(Item::Message(m)) => m.seq.to_string(),
        Some(Item::Pending { .. }) => "pending".into(),
        None => "end".into(),
    }
}

/// Each seed gets a fresh workspace. No wall-clock timing or server-generated ID chooses a step.
#[sqlx::test(migrations = "../rivet-server/migrations")]
async fn randomized_sync(db: PgPool) {
    // Each seed invites Bob to a new workspace. A long seed list must not reach the hourly cap.
    let mut limits = LimitRules::default();
    limits.invite_account.max = u32::MAX;
    let accounts = accounts(serve_with(db, AppOptions { limits, ..AppOptions::default() }).await).await;
    // Alongside long delays (7) and reversed pages (54), try replying to a deleted root
    // with replies (21), without any (93), and after its last reply is deleted (155).
    let seeds = std::env::var("RIVET_SYNC_SEEDS").unwrap_or_else(|_| "0,2,6,7,8,15,17,21,29,54,93,155".into());
    let mut failed = Vec::new();
    for seed in seeds.split(',') {
        let seed = seed.trim().parse::<u64>().unwrap();
        eprintln!("seed {seed} (0 Ada, 1 Bob)");
        let people = workspace(&accounts).await;
        let mut live = Store::new(people[0].call(Boot {}).await.unwrap()).unwrap();
        let named = |name| live.channels().find(|e| e.channel.name == name).unwrap().channel.id;
        let general = named("general");
        let other = named("random");
        let bob = live.members().find(|m| m.id != live.me().id).unwrap().id;
        let (_handle, mut updates) = gateway::connect(people[0].clone(), live.seq());
        drive_until(&mut updates, &mut live, Timestamp::UNIX_EPOCH, |_, u| matches!(u, Update::Online { .. })).await;
        let dm = people[0].call(OpenDirect { members: vec![bob] }).await.unwrap().channel.id;
        eprintln!("general {general}, direct {dm}");
        let views = vec![(general, None), (dm, None), (other, None)];
        for &view in &views {
            load(&people[0], &mut live, view, Anchor::Latest).await;
        }
        let mut run = Run { rng: StdRng::seed_from_u64(seed), people, live, updates, held: vec![], views, errors: vec![] };
        if run.rng.random_ratio(1, 16) {
            run.burst(general, dm, other).await;
        } else {
            run.actions(general, dm).await;
        }

        // Last event must be visible even if a previous write notified only Bob.
        run.people[0].call(MarkRead { channel: other, seq: EventSeq::ZERO }).await.unwrap();
        let fresh = Store::new(run.people[0].call(Boot {}).await.unwrap()).unwrap();
        while !run.held.is_empty() {
            if run.rng.random_bool(0.25) {
                run.advance(fresh.seq()).await;
            }
            run.deliver();
        }
        run.advance(fresh.seq()).await;
        run.compare(fresh).await;
        if !run.errors.is_empty() {
            failed.push(seed);
            for error in run.errors {
                eprintln!("seed {seed} differs: {error}");
            }
        }
    }
    assert!(failed.is_empty(), "Store differs from server for seeds {failed:?}");
}
