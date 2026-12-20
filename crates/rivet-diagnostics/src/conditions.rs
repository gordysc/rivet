//! Local, reversible network simulation. The proxy never replays a write.

use std::time::Duration;

/// One rule. Unset fields leave the corresponding transport behaviour unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rule {
    /// Name displayed in the toolbar and recorded in the timeline.
    pub label: &'static str,
    /// Request delay in milliseconds.
    pub delay: u64,
    /// Maximum extra delay in milliseconds.
    pub jitter: u64,
    /// Per-stream throughput in KiB per second, or zero for unlimited.
    pub rate: u64,
    /// Fail every Nth matching request, or zero for none.
    pub every: u64,
    /// Synthetic HTTP error status.
    pub status: u16,
    /// Reject new upgrades and disconnect existing tunnels.
    pub cut: bool,
    /// Optional allowlisted method name.
    pub target: Option<&'static str>,
}

impl Rule {
    /// Builds a reproducible profile from a preset or space-separated custom options.
    pub fn parse(input: &str) -> Option<Self> {
        let mut rule = Self::default();
        rule.label = match input.trim() {
            "Normal" => "Normal",
            "Slow" => {
                rule.delay = 250;
                rule.rate = 128;
                "Slow"
            }
            "Unstable" => {
                rule.jitter = 400;
                rule.every = 4;
                rule.status = 503;
                "Unstable"
            }
            "Offline" => {
                rule.every = 1;
                rule.status = 503;
                rule.cut = true;
                "Offline"
            }
            "Gateway only" => {
                rule.cut = true;
                "Gateway only"
            }
            input if !input.is_empty() => {
                for pair in input.split_whitespace() {
                    let (key, value) = pair.split_once('=')?;
                    match key {
                        "method" => rule.target = Some(crate::labels::known(crate::labels::METHODS, value)?),
                        "ms" => rule.delay = value.parse().ok()?,
                        "jitter" => rule.jitter = value.parse().ok()?,
                        "kib" => rule.rate = value.parse().ok()?,
                        "every" => rule.every = value.parse().ok()?,
                        "status" => rule.status = value.parse().ok()?,
                        _ => return None,
                    }
                }
                if rule.delay > 120000 || rule.jitter > 60000 || rule.rate > 1_000_000 || rule.every > 10000 {
                    return None;
                }
                if rule.status != 0 {
                    if !(400..=599).contains(&rule.status) {
                        return None;
                    }
                    rule.every = rule.every.max(1);
                } else if rule.every > 0 {
                    return None;
                }
                "Custom"
            }
            _ => return None,
        };
        Some(rule)
    }

    /// Holds one chunk at a time to preserve backpressure on uploads, downloads and WebSockets.
    pub fn pace(self, n: usize) -> Duration {
        if self.rate == 0 { Duration::ZERO } else { Duration::from_secs_f64(n as f64 / (self.rate as f64 * 1024.0)) }
    }
}

/// The counter resets whenever a developer applies a rule.
#[derive(Default)]
pub struct Conditions {
    /// Profile selected in the local UI.
    pub rule: Rule,
    /// Number of matching requests since activation.
    pub count: u64,
}

impl Conditions {
    /// Returns a delay, stream limits and an optional rejection before contacting the server.
    pub fn next(&mut self, name: &str) -> (Duration, Rule, Option<u16>) {
        let rule = self.rule;
        if rule.target.is_some_and(|target| target != name) {
            return (Duration::ZERO, Rule::default(), None);
        }
        self.count = self.count.wrapping_add(1);
        let error = if rule.cut && name == "gateway" {
            Some(503)
        } else if rule.every != 0 && self.count.is_multiple_of(rule.every) {
            Some(rule.status)
        } else {
            None
        };
        // Deterministic jitter makes reproductions repeatable.
        let jitter = self.count.wrapping_mul(0x9e37_79b9_7f4a_7c15) % (rule.jitter + 1);
        (Duration::from_millis(rule.delay + jitter), rule, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Calls to unrelated routes do not consume the failure interval.
    #[test]
    fn target_is_exact_and_only_errors_can_be_injected() {
        assert!(Rule::parse("status=200").is_none());
        assert!(Rule::parse("method=unlisted").is_none());
        let mut c = Conditions { rule: Rule::parse("method=messages.post status=429 every=2").unwrap(), count: 0 };
        assert_eq!(c.next("messages.post").2, None);
        assert_eq!(c.next("messages.history").2, None);
        assert_eq!(c.next("messages.post").2, Some(429));
    }
}
