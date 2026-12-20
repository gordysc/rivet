//! Allow only known labels into a capture. Unknown input never becomes display text.

/// Finds a static label without storing any bytes from the original input.
pub fn known(set: &[&'static str], input: &str) -> Option<&'static str> {
    set.iter().copied().find(|&name| name == input)
}

include!(concat!(env!("OUT_DIR"), "/protocol.rs"));

/// Other fixed names the proxy and launcher can produce.
const LOCAL: &[&str] = &[
    "",
    "Unknown route",
    "Unknown tag",
    "Unknown method",
    "Other log message",
    "health",
    "gateway",
    "links.image",
    "files.upload",
    "files.thumbnail",
    "files.download",
    "Close",
    "Control ping",
    "Control pong",
    "Text",
    "Binary",
    "Fragment",
    "Invalid frame header",
    "Disconnected",
    "Tunnel failed",
    "Upgrade failed",
    "Process sampling unavailable",
    "Process exited",
    "MCP unavailable. Check the local socket permissions.",
    "Account",
    "Workspace",
    "Canvas",
    "Thread",
    "Reconnect",
    "Recovered",
    "Memory surge",
    "Slow transfer",
    "Gateway cut",
    "Simulated failure",
    "Unknown",
    "Bookmark",
    "Reproduce",
    "Before",
    "After",
    "Retry",
    "Start",
    "End",
    "Answer",
    "Call",
    "files_sweep",
    "thumbnails",
    "status_expiry",
    "reminders_due",
    "saved_due",
    "scheduled_messages",
    "link_previews",
    "link_preview_sweep",
    "presence_refresh",
    "presence_sweep",
    "scheduled_statuses",
    "message_retention",
    "released_holds",
    "event_log_trim",
    "sso_sweep",
    "app_events",
    "workspace_exports",
    "exports_sweep",
    "workspace_imports",
    "Action",
    "Dispatch",
    "Frame",
    "Link",
    "WS",
    "GET",
    "HEAD",
    "POST",
    "Other",
    "Partial",
    "Receive",
    "Send",
    "INFO",
    "DEBUG",
    "WARN",
    "ERROR",
    "TRACE",
    "Incident",
    "Condition",
    "Cache",
    "Health",
    "Offline",
    "Slow",
    "Normal",
    "Unstable",
    "Custom",
    "Gateway only",
];

/// Re-intern imported labels against the static vocabulary. Unknown text never reaches the UI or agents.
pub fn label<'de, D: serde::Deserializer<'de>>(de: D) -> Result<&'static str, D::Error> {
    let raw = <String as serde::Deserialize>::deserialize(de)?;
    Ok([METHODS, TAGS, LOGS, LOCAL].into_iter().find_map(|set| known(set, &raw)).unwrap_or("Unknown"))
}

/// Parses only operation numbers in our own header format.
pub fn trace_id(value: &str) -> Option<u64> {
    value.strip_prefix("rivet-diag-")?.parse().ok()
}

/// Fixed tracing messages without their dynamic fields.
pub const LOGS: &[&str] = &[
    "Slow query",
    "Presentation",
    "frame deadline missed",
    "presentation unavailable",
    "request completed",
    "database begin",
    "workspace lock",
    "database commit",
    "server health",
    "render frame",
    "frame link",
    "desktop action",
    "desktop dispatch",
    "desktop callback",
    "store apply",
    "window stalled",
    "cache counts",
    "gateway reconnect",
    "RIVET_SECRET_KEY is not set; cannot check TOTP codes",
    "a gateway connection failed",
    "a request failed",
    "an event is for nobody",
    "couldn't abort dropped multipart upload",
    "couldn't abort multipart upload",
    "couldn't announce presence after presence.set; queued for retry",
    "couldn't build outgoing mail",
    "couldn't clear completed storage deletion",
    "couldn't clear expired statuses",
    "couldn't finish a presence grace period",
    "couldn't finish expired presence grace period; will retry",
    "couldn't make a thumbnail",
    "couldn't pass on a signal",
    "couldn't reach the other servers",
    "couldn't read preferences",
    "couldn't read the keychain",
    "couldn't read the log",
    "couldn't read what was saved",
    "couldn't release a storage key; the sweep takes it when its claim runs out",
    "couldn't remove a closed connection; queued for retry",
    "couldn't remove a token from the keychain",
    "couldn't remove file bytes; sweep will retry",
    "couldn't save state",
    "couldn't send mail",
    "couldn't set the window's icon",
    "couldn't start the background runtime",
    "couldn't start the background saver thread",
    "couldn't write to the keychain",
    "end of stream",
    "file sweep failed",
    "finished processing request",
    "gateway connect failed",
    "gateway connect timed out",
    "gateway pong timed out",
    "gateway read failed",
    "gateway round trip",
    "gateway received an unreadable frame",
    "ignoring X-Forwarded-For because RIVET_TRUSTED_PROXIES is 0; set RIVET_TRUSTED_PROXIES when running behind a reverse proxy so callers don't share one rate limit",
    "ignoring a file that can't be read",
    "ignoring a preferences file that can't be used",
    "listening",
    "lost the connection to Redis",
    "mail delivery failed; retrying",
    "opening window",
    "rate limit check on Redis failed; falling back to memory",
    "received response",
    "response failed",
    "retry of presence reconcile failed; keeping queued",
    "sending request",
    "started processing request",
    "stopping",
    "stopping status expiry loop",
    "sweep couldn't remove file bytes",
    "upload stream ended early",
];

#[cfg(test)]
mod tests {
    use super::*;
    /// Cover the macro forms and all four frame, signal and event declarations.
    #[test]
    fn generated_protocol_keeps_known_labels() {
        assert!(METHODS.len() >= 238);
        for name in ["canvases.apply", "lists.listItems", "apps.list", "emoji.list", "auth.sso.start"] {
            assert!(METHODS.contains(&name));
        }
        for tag in ["ping", "ready", "modal_opened", "canvas_access_changed", "list_item_updated"] {
            assert!(TAGS.contains(&tag));
        }
        assert!(!TAGS.contains(&"unknown"));
    }
}
