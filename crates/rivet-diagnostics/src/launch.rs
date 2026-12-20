//! Starts the local listener, optional child processes and Rune window.

use std::env;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rune::AppSpec;
use tokio::net::TcpListener;

use crate::capture::Monitor;
use crate::ui::Console;
use crate::{demo, processes, proxy, ui};

/// Initial desktop window dimensions in points.
const SIZE: (f32, f32) = (1320.0, 850.0);
/// Leaves room for all three plots and the inspector.
const MIN: (f32, f32) = (1060.0, 660.0);
/// Repeatable states for headless inspection.
const SCENES: &[(&str, fn(&mut Console))] = &[
    ("empty", |_| {}),
    ("traffic", demo::traffic),
    ("inspect", demo::inspect),
    ("problems", demo::problems),
    ("methods", demo::methods),
    ("gateway", demo::gateway),
    ("nearby", demo::nearby),
    ("trace", demo::trace),
    ("rendering", demo::rendering),
    ("conditions", demo::conditions),
    ("pending", demo::pending),
    ("health", demo::health),
    ("compare", demo::compare),
    ("incidents", demo::incidents),
    ("bookmarks", demo::bookmarks),
    ("actions", |s| {
        demo::trace(s);
        s.select("Actions");
    }),
    ("slowest", |s| {
        demo::traffic(s);
        s.select("Slowest");
    }),
];

/// Both ends of the proxy are strictly local.
#[derive(Clone, Copy)]
pub struct Settings {
    /// Client-facing IPv4 loopback port.
    pub port: u16,
    /// Actual development server.
    pub server: SocketAddr,
}

impl Default for Settings {
    fn default() -> Self {
        Self { port: 7410, server: (Ipv4Addr::LOCALHOST, 7400).into() }
    }
}

impl Settings {
    /// Rejects routable destinations and accidental proxy loops before opening sockets.
    fn read() -> Result<Self> {
        let settings = Self {
            port: env::var("RIVET_PROXY_PORT")
                .unwrap_or_else(|_| "7410".into())
                .parse()
                .context("Set RIVET_PROXY_PORT to a port number.")?,
            server: env::var("RIVET_LISTEN")
                .unwrap_or_else(|_| "127.0.0.1:7400".into())
                .parse()
                .context("Set RIVET_LISTEN to a loopback address and port.")?,
        };
        ensure!(settings.server.ip().is_loopback(), "Use a loopback address for RIVET_LISTEN.");
        ensure!(
            settings.port != 0 && settings.server.port() != 0 && settings.port != settings.server.port(),
            "Choose two distinct nonzero ports."
        );
        Ok(settings)
    }
}

/// Shares the same fonts with the desktop app.
fn spec() -> AppSpec<Console> {
    AppSpec {
        fonts: rivet::launch::spec().fonts,
        families: ("Geist", "Geist Mono"),
        min_size: Some(MIN),
        scenes: SCENES,
        ..AppSpec::new("Rivet Diagnostics", SIZE, Console::default, ui::view)
    }
}

/// Runs headless scenes without launching processes or opening a network connection.
pub fn run() -> Result<()> {
    if rune::is_headless() {
        rune::App::new(spec()).run();
        return Ok(());
    }
    let settings = Settings::read()?;
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().build()?;
    let listener = runtime
        .block_on(TcpListener::bind((Ipv4Addr::LOCALHOST, settings.port)))
        .context("Cannot bind the proxy. Choose another RIVET_PROXY_PORT.")?;
    let monitor = Monitor::new();
    let agent_monitor = monitor.clone();
    runtime.spawn(async move {
        if crate::mcp::listen(settings.port, agent_monitor.clone()).await.is_err() {
            agent_monitor.log(crate::capture::Source::Proxy, "ERROR", "MCP unavailable. Check the local socket permissions.");
        }
    });
    let router = proxy::router(settings.server, monitor.clone());
    runtime.spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let mut ids = [None, None, Some(std::process::id())];
    let children = if env::var("RIVET_DIAGNOSTICS_LAUNCH").as_deref() == Ok("1") {
        let pair = runtime.block_on(processes::launch(settings, &monitor))?;
        ids[0] = pair[0].id();
        ids[1] = pair[1].id();
        Some(pair)
    } else {
        for (slot, name) in ids.iter_mut().zip(["RIVET_CLIENT_PID", "RIVET_SERVER_PID"]) {
            if let Ok(value) = env::var(name) {
                *slot = Some(value.parse().context("Supply a numeric process ID.")?);
            }
        }
        None
    };
    // Rune normally exits without running destructors. Return from the event loop to reap both children.
    rune::orderly_exit();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let watcher = runtime.spawn(processes::watch(monitor.clone(), ids, children, stopped));
    rune::set_app_id("dev.rivet.Diagnostics");
    let control = monitor.clone();
    let app = spec().with_init(move || Console { settings, monitor: Some(control), ..Console::default() }).tab_visits_controls(true);
    let quit = app.handle();
    runtime.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            quit.quit();
        }
    });
    let window = app.handle();
    runtime.spawn(async move {
        // A busy or minimized window must never accumulate a queue of stale captures.
        let pending = Arc::new(AtomicBool::new(false));
        loop {
            if !pending.swap(true, Ordering::Relaxed) {
                let done = pending.clone();
                let snapshot = monitor.snapshot();
                window.update_if(move |s, _| {
                    let changed = s.refresh(snapshot);
                    done.store(false, Ordering::Relaxed);
                    changed
                });
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
    let result = app.try_run();
    let _ = stop.send(());
    runtime.block_on(watcher).context("Cannot finish process monitoring. Check the child processes.")?;
    runtime.shutdown_timeout(Duration::from_secs(2));
    result.map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends a real pointer click to the keyed control.
    fn press(rt: &mut rune::Runtime<Console>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("Missing {key}"));
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        rt.settle_all();
    }

    #[test]
    fn inspect_an_exchange_and_drill_down_from_the_rankings() {
        let mut rt = rune::App::new(spec()).headless_runtime(SIZE, rune::Env::new(true, 1.0));
        rt.update(|state, _| demo::traffic(state));
        rt.frame(0.0);
        press(&mut rt, "record-88");
        assert_eq!(rt.state.selected.unwrap().id, 88);
        press(&mut rt, "nearby");
        assert!(rt.state.frozen);
        assert_eq!(rt.state.query.text, "@87043");
        press(&mut rt, "all-times");
        press(&mut rt, "tab-Methods");
        press(&mut rt, "method-messages.history");
        assert_eq!(rt.state.tab, "HTTP");
        assert_eq!(rt.state.query.text, "messages.history");
        press(&mut rt, "freeze");
        assert!(!rt.state.frozen);
    }

    #[test]
    fn export_saves_the_snapshot_from_before_the_dialog_opened() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("snapshot.json");
        let mut rt = rune::App::new(spec()).headless_runtime(SIZE, rune::Env::new(true, 1.0));
        rt.update(|state, _| demo::problems(state));
        rt.frame(0.0);
        press(&mut rt, "export");
        rt.update(|s, _| s.data.records.clear());
        rt.resolve_file_dialog(Some(path.clone())).unwrap();
        rt.frame(1.0);
        assert!(rt.state.export.as_ref().unwrap().recv_timeout(Duration::from_secs(5)).unwrap());
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved["records"].as_array().unwrap().len(), 90);
        assert_eq!(saved["samples"].as_array().unwrap().len(), 90);
    }

    /// A real drag freezes a range. The same controls restore the full chart and switch conditions.
    #[test]
    fn zoom_and_apply_conditions() {
        let mut rt = rune::App::new(spec()).headless_runtime(SIZE, rune::Env::new(true, 1.0));
        rt.update(|s, _| {
            demo::traffic(s);
            s.monitor = Some(Monitor::new());
        });
        rt.frame(0.0);
        let (x, y) = rt.find("range-0").unwrap();
        rt.pointer_move(x - 70.0, y);
        rt.frame(0.0);
        assert!(rt.state.hover.is_some());
        rt.pointer_down(x - 70.0, y);
        rt.pointer_move(x + 70.0, y);
        rt.pointer_up(x + 70.0, y);
        rt.frame(0.0);
        rt.settle_all();
        assert!(rt.state.range.is_some());
        assert!(rt.state.frozen);
        assert!(rt.state.visible().samples.len() < 90);
        press(&mut rt, "reset-range");
        press(&mut rt, "conditions");
        press(&mut rt, "preset-Offline");
        assert_eq!(rt.state.condition, "Offline");
        press(&mut rt, "preset-Normal");
        assert_eq!(rt.state.condition, "Normal");
    }

    /// Opening a separate incident snapshot preserves the events preceding the trigger.
    #[test]
    fn incident_can_be_inspected_after_eviction() {
        let mut rt = rune::App::new(spec()).headless_runtime(SIZE, rune::Env::new(true, 1.0));
        rt.update(|s, _| {
            demo::incidents(s);
            s.data.records.clear();
        });
        rt.frame(0.0);
        press(&mut rt, "open-incident");
        assert!(rt.state.frozen);
        assert_eq!(rt.state.data.records.len(), 91);
    }

    #[test]
    fn every_console_scene_draws_in_both_themes() {
        for (name, scene) in SCENES {
            for size in [SIZE, MIN] {
                for dark in [true, false] {
                    let mut rt = rune::App::new(spec()).headless_runtime(size, rune::Env::new(dark, 1.0));
                    rt.update(|state, _| scene(state));
                    rt.frame(0.0);
                    rt.frame(1.0);
                    assert!(rt.find("console").is_some(), "{name}");
                }
            }
        }
    }
}
