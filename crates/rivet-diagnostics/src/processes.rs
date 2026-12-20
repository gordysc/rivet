//! Starts local development builds, reads structured log pipes and samples selected process IDs.

use std::env;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use crate::capture::{Details, Frame, Monitor, Record, Sample, Source, Usage};
use crate::labels::{LOGS, METHODS, known};
use crate::launch::Settings;

/// Starts the server and waits for its own bind confirmation before launching the client.
pub async fn launch(settings: Settings, monitor: &Monitor) -> Result<[Child; 2]> {
    let (ready, listening) = oneshot::channel();
    let mut server = program("rivet-server")?
        .env("RIVET_LISTEN", settings.server.to_string())
        .env("RIVET_LOG_JSON", "true")
        .env("RIVET_LOG", "warn,rivet_server=debug,rivet_probe=debug")
        .spawn()
        .context("Cannot start the server. Build rivet-server first.")?;
    if let Some(stdout) = server.stdout.take() {
        tokio::spawn(read_logs(stdout, Source::Server, monitor.clone(), Some(ready)));
    }
    if let Some(stderr) = server.stderr.take() {
        tokio::spawn(read_logs(stderr, Source::Server, monitor.clone(), None));
    }
    tokio::time::timeout(Duration::from_secs(45), listening)
        .await
        .context("The server did not start in time. Check the development database.")?
        .context("The server stopped. Check the port and database with make server/run.")?;
    let mut client = program("rivet")?
        .env("RIVET_DIAGNOSTICS_PORT", settings.port.to_string())
        .env("RIVET_LOG", "warn,rivet=debug,rivet_client=debug")
        .stdout(Stdio::null())
        .spawn()
        .context("Cannot start the desktop app. Build rivet first.")?;
    if let Some(stderr) = client.stderr.take() {
        tokio::spawn(read_logs(stderr, Source::Client, monitor.clone(), None));
    }
    Ok([client, server])
}

/// Runs the sibling executable directly. Dropping its handle also stops it on startup failure.
fn program(name: &str) -> Result<Command> {
    let path = env::current_exe()?.with_file_name(format!("{name}{}", env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(path);
    cmd.kill_on_drop(true).stdin(Stdio::null()).stderr(Stdio::piped()).stdout(Stdio::piped());
    Ok(cmd)
}

/// Discards unstructured output and dynamic fields, even when a library logs an unexpected error.
fn log_record(line: &[u8], source: Source) -> Option<Record> {
    let value = serde_json::from_slice::<Value>(line).ok()?;
    let kind = known(&["DEBUG", "INFO", "WARN", "ERROR", "TRACE"], value["level"].as_str()?)?;
    let fields = &value["fields"];
    let name = known(LOGS, fields["message"].as_str()?).unwrap_or("Other log message");
    let status = fields["status"].as_u64().and_then(|s| u16::try_from(s).ok()).filter(|s| (100..600).contains(s));
    let mut row = Record { source, name, kind, status, problem: matches!(kind, "WARN" | "ERROR"), ..Record::default() };
    let request_id = |span: &Value| span["request_id"].as_str().and_then(crate::labels::trace_id);
    row.trace =
        fields["trace"].as_u64().or_else(|| request_id(&value["span"])).or_else(|| value["spans"].as_array()?.iter().find_map(request_id));
    row.seq = fields["seq"].as_u64();
    row.first_seq = fields["first_seq"].as_u64();
    row.frame_id = fields["frame_id"].as_u64();
    row.scope = fields["scope"].as_u64();
    row.elapsed_us = fields["elapsed_us"].as_u64();
    if value["target"] == "sqlx::query" && fields["slow_threshold"].is_string() {
        row.name = "Slow query";
        row.elapsed_us = fields["elapsed_secs"].as_f64().map(|v| (v * 1_000_000.0) as u64);
    }
    match name {
        "request completed" if source == Source::Server => {
            row.name = crate::proxy::route(fields["http.route"].as_str().unwrap_or_default());
            row.kind = "Answer";
            row.status = fields["http.status"].as_u64().and_then(|s| u16::try_from(s).ok()).filter(|s| (100..600).contains(s));
            row.problem |= row.status.is_some_and(|v| v >= 400);
            row.elapsed_us = fields["latency_ms"].as_u64()?.checked_mul(1000);
        }
        "render frame" => {
            let frame: Frame = serde_json::from_value(fields.clone()).ok()?;
            row.name = known(&["Account", "Workspace", "Thread", "Canvas"], fields["view"].as_str()?).unwrap_or("Unknown");
            row.kind = "Frame";
            row.problem = frame.skipped || row.elapsed_us.is_some_and(|us| us > frame.budget_us);
            row.details = Some(Details::Frame(frame));
        }
        "frame deadline missed" | "presentation unavailable" => {
            row.kind = "Presentation";
            row.problem = name == "frame deadline missed";
        }
        "frame link" => row.kind = "Link",
        "cache counts" => {
            row.kind = "Cache";
            row.details = Some(Details::Cache(
                ["channels", "threads", "messages", "lists", "canvases"].map(|key| fields[key].as_u64().unwrap_or_default()),
            ));
        }
        "server health" => {
            row.kind = "Health";
            row.details = Some(Details::Health(serde_json::from_value(fields.clone()).ok()?));
        }
        _ => {}
    }
    if matches!(name, "sending request" | "received response" | "desktop dispatch" | "desktop action") {
        row.name = fields["method"].as_str().and_then(|method| known(METHODS, method)).unwrap_or("Unknown method");
        row.kind = if name == "desktop action" {
            "Action"
        } else if name == "desktop dispatch" {
            "Dispatch"
        } else if status.is_some() {
            "Answer"
        } else {
            "Call"
        };
        row.problem = status.is_some_and(|s| s >= 400) || fields["failed"] == true;
    }
    if source == Source::Server && matches!(name, "started processing request" | "finished processing request" | "end of stream") {
        if let Some(uri) = value["span"]["uri"].as_str() {
            row.name = crate::proxy::route(uri.split('?').next().unwrap_or_default());
            row.kind = match name {
                "started processing request" => "Start",
                "end of stream" => "End",
                _ => "Answer",
            };
        }
        row.elapsed_us =
            fields["latency"].as_str().and_then(|v| v.strip_suffix(" ms")).and_then(|ms| ms.parse::<u64>().ok()?.checked_mul(1000));
        row.problem |= status.is_some_and(|s| s >= 400);
    }
    Some(row)
}

/// Drains both pipes continuously. A giant or malformed line cannot grow the history or block the child.
async fn read_logs(pipe: impl AsyncRead + Unpin, source: Source, monitor: Monitor, mut ready: Option<oneshot::Sender<()>>) {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    let mut oversized = false;
    while let Ok(bytes) = reader.fill_buf().await {
        if bytes.is_empty() {
            break;
        }
        let end = bytes.iter().position(|&byte| byte == b'\n');
        let n = end.map_or(bytes.len(), |i| i + 1);
        oversized |= line.len() + n > 32 * 1024;
        if !oversized {
            line.extend_from_slice(&bytes[..n]);
        }
        reader.consume(n);
        if end.is_some() {
            if !oversized && let Some(row) = log_record(&line, source) {
                if row.name == "listening"
                    && let Some(tx) = ready.take()
                {
                    let _ = tx.send(());
                }
                monitor.record(row);
            }
            line.clear();
            oversized = false;
        }
    }
}

/// Samples the client, server and proxy off the window thread. Stops tracking exited children.
pub async fn watch(monitor: Monitor, mut ids: [Option<u32>; 3], mut children: Option<[Child; 2]>, mut stopped: oneshot::Receiver<()>) {
    let mut system = System::new().ok();
    if system.is_none() {
        monitor.log(Source::Proxy, "WARN", "Process sampling unavailable");
    }
    let mut previous = None;
    loop {
        if let Some(pair) = &mut children {
            for (i, child) in pair.iter_mut().enumerate() {
                if ids[i].is_some()
                    && let Ok(Some(status)) = child.try_wait()
                {
                    ids[i] = None;
                    monitor.log([Source::Client, Source::Server][i], if status.success() { "INFO" } else { "ERROR" }, "Process exited");
                }
            }
        }
        let processes = system.as_mut().map(|s| usage(s, ids)).unwrap_or_default();
        let now = Instant::now();

        {
            let mut capture = monitor.lock();
            let (then, up, down) = previous.unwrap_or((now, capture.up, capture.down));
            let seconds = now.duration_since(then).as_secs_f32().max(0.001);
            let sent = (capture.up - up) as f32 / seconds;
            let received = (capture.down - down) as f32 / seconds;
            previous = Some((now, capture.up, capture.down));
            capture.sample(Sample { at_ms: monitor.now(), processes, sent, received });
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            _ = &mut stopped => break,
        }
    }
    if let Some(pair) = &mut children {
        for child in pair {
            // kill waits for termination. A process that already exited needs no further action.
            let _ = child.kill().await;
        }
    }
}

/// Asks the OS only for counters, without reading command lines or environments.
fn usage(system: &mut System, ids: [Option<u32>; 3]) -> [Option<Usage>; 3] {
    let pids: Vec<_> = ids.into_iter().flatten().map(Pid::from_u32).collect();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        true,
        ProcessRefreshKind::nothing().without_tasks().with_cpu().with_memory().with_disk_usage(),
    );
    ids.map(|id| {
        let pid = id?;
        let process = system.process(Pid::from_u32(pid))?;
        let io = process.disk_usage();
        Some(Usage { pid, cpu: process.cpu_usage(), memory: process.memory(), read: io.total_read_bytes, written: io.total_written_bytes })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rejected body keeps its successful header status and appears in Problems.
    #[test]
    fn failed_download_is_a_problem_even_with_successful_headers() {
        let line = br#"{"level":"DEBUG","fields":{"message":"received response","method":"messages.history","trace":7,"status":200,"elapsed_us":32,"failed":true}}"#;
        let row = log_record(line, Source::Client).unwrap();
        assert_eq!((row.kind, row.trace, row.status, row.elapsed_us), ("Answer", Some(7), Some(200), Some(32)));
        assert!(row.problem);
    }

    /// The server emits route templates and whole milliseconds.
    #[test]
    fn current_server_trace_keeps_status_route_and_latency() {
        let row = log_record(br#"{"level":"INFO","fields":{"message":"request completed","http.route":"/api/canvases.apply","http.status":409,"latency_ms":7}}"#,Source::Server).unwrap();
        assert_eq!((row.name, row.elapsed_us, row.status, row.problem), ("canvases.apply", Some(7000), Some(409), true));
    }

    /// Only the numeric suffix on a diagnostics request can cross the capture boundary.
    #[test]
    fn nested_spans_keep_local_ids_and_discard_statement_text() {
        let row=log_record(br#"{"target":"sqlx::query","level":"WARN","fields":{"message":"unlisted","slow_threshold":"1s","elapsed_secs":1.5,"statement":"unlisted"},"spans":[{"request_id":"rivet-diag-45"}]}"#,Source::Server).unwrap();
        assert_eq!((row.name, row.trace, row.elapsed_us), ("Slow query", Some(45), Some(1_500_000)));
        assert!(!serde_json::to_string(&row).unwrap().contains("unlisted"));
        let row=log_record(br#"{"level":"DEBUG","fields":{"message":"server health","failing":"unlisted","delayed":"files_sweep"},"span":{"request_id":"unlisted"}}"#,Source::Server).unwrap();
        assert_eq!(row.trace, None);
        let Some(Details::Health(h)) = row.details else { panic!("Missing server health") };
        assert_eq!((h.failing, h.delayed), ("Unknown", "files_sweep"));
    }

    #[test]
    fn unknown_log_text_and_fields_never_reach_exports() {
        let row = log_record(br#"{"level":"WARN","fields":{"message":"unlisted","error":"unlisted"}}"#, Source::Server).unwrap();
        assert!(row.problem);
        assert!(!serde_json::to_string(&row).unwrap().contains("unlisted"));
        assert!(log_record(b"unstructured", Source::Client).is_none());
    }

    #[test]
    fn structured_server_events_keep_operation_and_timing_only() {
        let row = log_record(br#"{"level":"DEBUG","span":{"uri":"/api/workspaces.boot?private"},"fields":{"message":"finished processing request","latency":"7 ms","status":401}}"#, Source::Server).unwrap();
        assert_eq!((row.kind, row.name, row.elapsed_us), ("Answer", "workspaces.boot", Some(7000)));
        assert!(row.problem);
        assert!(!serde_json::to_string(&row).unwrap().contains("private"));
    }

    #[test]
    fn samples_our_own_process_and_leaves_missing_slots_empty() {
        let mut system = System::new().unwrap();
        let [client, _, proxy] = usage(&mut system, [None, None, Some(std::process::id())]);
        assert!(client.is_none());
        assert!(proxy.unwrap().memory > 0);
    }
}
