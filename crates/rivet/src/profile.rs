//! Optional Rune telemetry for the temporary development client. Only timings and counts leave this module.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::app::App;
use rune::{FrameStage, StageBoundary};

/// Ordinary launches do no timing or message allocation.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Links a callback or an applied event to the next drawn frame.
type Pending = (Option<u64>, Option<(u64, i64)>);

thread_local! {
    /// Only the window thread enqueues and drains these links.
    static PENDING:RefCell<Vec<Pending>>=const{RefCell::new(Vec::new())};
}

/// Starts a measurement only when the launcher requested one.
pub(crate) fn start() -> Option<Instant> {
    ENABLED.load(Ordering::Relaxed).then(Instant::now)
}

/// Limits retained links when the window stays minimized.
pub(crate) fn link(trace: Option<u64>, event: Option<(u64, i64)>) {
    PENDING.with_borrow_mut(|pending| {
        if pending.len() < 256 {
            pending.push((trace, event))
        }
    });
}

/// Accumulates repeated stages within a redraw. Layout can run more than once.
#[derive(Default)]
struct Phases {
    /// Entry timestamps for view, input, layout and paint.
    starts: [Option<rune::time::Instant>; 4],
    /// Stage wall times in microseconds.
    times: [u64; 4],
    /// Number of layout nodes and cumulative rebuilds.
    tree: (usize, u64),
    /// Current top-level view from a fixed set.
    view: &'static str,
}

/// Observes the main window and checks its event queue from a separate runtime thread.
pub(crate) fn observe(app: rune::App<App>, runtime: &tokio::runtime::Handle) -> rune::App<App> {
    ENABLED.store(true, Ordering::Relaxed);
    let handle = app.handle();
    runtime.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let (send, mut ack) = tokio::sync::oneshot::channel();
            handle.update_if(move |app, _| {
                let [channels, threads, messages, lists] = app.home.as_ref().map_or([0; 4], |home| home.store.cache_counts());
                let canvases = app.canvases.list.len() + usize::from(app.canvases.open.is_some());
                let _ = send.send((channels, threads, messages, lists, canvases));
                false
            });
            // Wait for this ping before posting another. A stuck window cannot grow its queue.
            let result = match tokio::time::timeout(Duration::from_millis(250), &mut ack).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!("window stalled");
                    ack.await
                }
            };
            let Ok((channels, threads, messages, lists, canvases)) = result else { break };
            tracing::debug!(channels, threads, messages, lists, canvases, "cache counts");
        }
    });
    let phases = Rc::new(RefCell::new(Phases::default()));
    // Some platforms have no presentation callback. Keep only the last 64 targets.
    let targets = Rc::new(RefCell::new(std::collections::BTreeMap::new()));
    let submitted = targets.clone();
    let stage = phases.clone();
    let tree = phases.clone();
    app.on_frame_stage(move |e| {
        if e.window() != Some("main") {
            return;
        }
        let mut p = stage.borrow_mut();
        let i = match e.stage() {
            FrameStage::Redraw if e.boundary() == StageBoundary::Begin => {
                p.times = [0; 4];
                p.starts = [None; 4];
                return;
            }
            FrameStage::View => 0,
            FrameStage::Input => 1,
            FrameStage::Layout => 2,
            FrameStage::Paint => 3,
            _ => return,
        };
        if e.boundary() == StageBoundary::Begin {
            p.starts[i] = Some(e.at());
        } else if let Some(start) = p.starts[i].take() {
            p.times[i] += e.at().saturating_duration_since(start).as_micros() as u64;
        }
    })
    .on_frame_drawn(move |rt| {
        let mut p = tree.borrow_mut();
        p.tree = (rt.stats.layout_total_nodes, rt.stats.rebuilds);
        p.view = if rt.state.canvases.visible {
            "Canvas"
        } else if rt.state.home.as_ref().is_some_and(|h| h.thread.is_some()) {
            "Thread"
        } else if rt.state.home.is_some() {
            "Workspace"
        } else {
            "Account"
        };
    })
    .on_frame_encoded(move |frame| {
        if frame.window() != Some("main") || frame.outcome() == rune::FrameOutcome::Unchanged {
            return;
        }
        let p = phases.borrow();
        let [view_us, input_us, layout_us, paint_us] = p.times;
        let elapsed_us = frame.started().map_or(0, |start| frame.at().saturating_duration_since(start).as_micros() as u64);
        let budget_us = (1_000_000.0 / frame.refresh_hz().filter(|v| *v > 0.0).unwrap_or(60.0)).round() as u64;
        let skipped = frame.outcome() == rune::FrameOutcome::Skipped;
        let frame_id = frame.seq();
        if let Some(target) = frame.presents_at() {
            let mut pending = submitted.borrow_mut();
            if pending.len() >= 64 {
                pending.pop_first();
            }
            pending.insert(frame_id, (target, budget_us));
        }
        tracing::debug!(
            frame_id,
            view = p.view,
            view_us,
            input_us,
            layout_us,
            paint_us,
            encode_us = (frame.encode_ms().unwrap_or_default() * 1000.0) as u64,
            nodes = p.tree.0,
            rebuilds = p.tree.1,
            elapsed_us,
            budget_us,
            skipped,
            "render frame"
        );
        if !skipped {
            PENDING.with_borrow_mut(|pending| {
                for (trace, event) in pending.drain(..) {
                    tracing::debug!(trace, scope = event.map(|v| v.0), seq = event.map(|v| v.1), frame_id, "frame link");
                }
            });
        }
    })
    .on_frame_presented(move |presented| {
        if presented.window() != Some("main") {
            return;
        }
        let frame_id = presented.seq();
        let target = targets.borrow_mut().remove(&frame_id);
        if let Some(at) = presented.presented_at() {
            if let Some((target, budget)) = target {
                let elapsed_us = at.saturating_duration_since(target).as_micros() as u64;
                if elapsed_us > budget / 2 {
                    tracing::debug!(frame_id, elapsed_us, "frame deadline missed");
                }
            }
        } else {
            tracing::debug!(frame_id, "presentation unavailable");
        }
    })
}
