//! Client-side model call throttling.
//!
//! Some endpoints reject bursts of requests (per-minute quotas, "QPS 限 1" style
//! gateways, shared trial keys). The overload retry in `session.rs` only reacts
//! *after* a 429; this gate spaces the calls out *before* they are sent.
//!
//! One [`RateLimiter`] per process, shared by every model call: the main agent
//! turn (`session.rs::make_stream_fn`), sub-agents, the compaction summarizer
//! and the AI commit-message draft. Gates are keyed by the call target — base
//! URL + model id + key fingerprint — never by session, so two sessions (or a
//! parent and its sub-agent) calling the same model queue behind each other
//! instead of racing past the provider's quota. Calls to a different model or
//! endpoint never wait on each other, which is what makes per-model limits
//! meaningful.
//!
//! Two limits are enforced together:
//!   * `min_interval_ms` — at most one request start per window;
//!   * `rpm_per_min` — a token bucket over one minute, so several sub-agents may
//!     start together and then stay inside the minute budget.
//!
//! Waiting is always cancellable (`opts.signal` / the session's cancel flag), so
//! a queued call disappears as soon as the user interrupts the run. The gate is
//! entered once per attempt, before the HTTP request is issued — an overload
//! retry waits its turn again.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::protocol::{ModelRateLimit, now_ms};

const MINUTE_MS: u64 = 60_000;
/// Granularity of the cancellable sleep while queued.
const MAX_HOP_MS: u64 = 250;

/// Throttle state for one call target (endpoint + model + key).
#[derive(Default)]
struct Gate {
    /// unix-ms at which the last request started; `0` = never started.
    last_start_ms: u64,
    /// RPM token-bucket state: the bucket's minute origin and the requests
    /// charged to it. The bucket slides — after one minute the count decays to
    /// whatever is older than a minute (smooth refill).
    minute_start_ms: u64,
    used: f64,
}

impl Gate {
    /// When the next request may start, in unix-ms (`now` = current unix-ms).
    fn ready_at(&self, now: u64, limits: &ModelRateLimit) -> u64 {
        let mut ready = now;
        if limits.min_interval_ms > 0 && self.last_start_ms > 0 {
            ready = ready.max(self.last_start_ms + limits.min_interval_ms);
        }
        if limits.rpm_per_min > 0.0 {
            let (origin, used) = self.slide(now, limits.rpm_per_min);
            if used + 1.0 > limits.rpm_per_min {
                // The bucket must shed `used + 1 - rpm` requests before this
                // one fits; one request refills in minute / rpm ms.
                let shed = used + 1.0 - limits.rpm_per_min;
                let wait_ms = (shed * MINUTE_MS as f64 / limits.rpm_per_min).ceil() as u64;
                ready = ready.max(origin + wait_ms);
            }
        }
        ready
    }

    /// Slide the minute window to `now`, returning the (origin, used) state.
    fn slide(&self, now: u64, rpm: f64) -> (u64, f64) {
        if self.minute_start_ms == 0 {
            return (now, 0.0);
        }
        let elapsed = now.saturating_sub(self.minute_start_ms);
        if elapsed < MINUTE_MS {
            return (self.minute_start_ms, self.used);
        }
        let minutes = (elapsed / MINUTE_MS) as f64;
        (
            self.minute_start_ms + (elapsed / MINUTE_MS) * MINUTE_MS,
            (self.used - minutes * rpm).max(0.0),
        )
    }
}

/// Process-wide throttle shared by every model call.
#[derive(Default)]
pub struct RateLimiter {
    gates: Mutex<HashMap<String, Gate>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// How long a request under `limits` would currently have to wait. Read-only:
    /// used to explain a pause before actually queueing.
    pub fn wait_duration(&self, limits: &ModelRateLimit) -> Duration {
        if !limits.enabled() {
            return Duration::ZERO;
        }
        let gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms().max(0) as u64;
        match gates.get(&limits.target) {
            Some(gate) => Duration::from_millis(gate.ready_at(now, limits).saturating_sub(now)),
            None => Duration::ZERO,
        }
    }

    /// Wait until a request under `limits` may start.
    ///
    /// Reserves the slot *before* sleeping so concurrent waiters on the same
    /// target queue in arrival order instead of all waking on the same tick.
    /// Returns early when `cancel` fires; the caller decides whether that counts
    /// as a cancelled run.
    pub async fn acquire(&self, limits: &ModelRateLimit, cancel: Option<&CancellationToken>) {
        if !limits.enabled() {
            return;
        }
        let delay = self.reserve(limits);
        if delay == 0 {
            return;
        }
        let mut remaining = delay;
        while remaining > 0 {
            let chunk = remaining.min(MAX_HOP_MS);
            match cancel {
                Some(token) => {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(chunk)) => {}
                        _ = token.cancelled() => return,
                    }
                }
                None => tokio::time::sleep(Duration::from_millis(chunk)).await,
            }
            remaining = remaining.saturating_sub(chunk);
        }
    }

    /// Claim the next free start slot and return how many ms to wait for it.
    fn reserve(&self, limits: &ModelRateLimit) -> u64 {
        let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms().max(0) as u64;
        let gate = gates.entry(limits.target.clone()).or_default();
        let ready = gate.ready_at(now, limits);
        // Reservation: take the slot now, the request starts at `ready`.
        gate.last_start_ms = ready;
        if limits.rpm_per_min > 0.0 {
            let (origin, used) = gate.slide(now, limits.rpm_per_min);
            gate.minute_start_ms = origin;
            gate.used = used + 1.0;
        }
        ready.saturating_sub(now)
    }
}

/// Build the throttle for one call target. `api_key` is folded into the target
/// (as a fingerprint, never the key itself) so two profiles sharing an endpoint
/// but using different keys — and therefore separate quotas — do not share a
/// gate.
pub fn limits_for(
    base_url: &str,
    model_id: &str,
    api_key: &str,
    min_interval_ms: u64,
    rpm_per_min: f64,
) -> ModelRateLimit {
    let limits = ModelRateLimit::new(min_interval_ms, rpm_per_min);
    if !limits.enabled() {
        return limits;
    }
    limits.with_target(format!(
        "{}|{}|{}",
        base_url.trim().trim_end_matches('/').to_ascii_lowercase(),
        model_id.trim(),
        key_fingerprint(api_key)
    ))
}

/// Non-cryptographic FNV-1a fingerprint: enough to tell keys apart without
/// keeping or logging the secret.
fn key_fingerprint(api_key: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in api_key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Human-readable wait notice for the `status` line, so a queued call explains
/// itself instead of looking hung.
pub fn waiting_text(limits: &ModelRateLimit, wait: Duration) -> String {
    let mut parts = Vec::new();
    if limits.rpm_per_min > 0.0 {
        parts.push(format!("{} 次/分", fmt_number(limits.rpm_per_min)));
    }
    if limits.min_interval_ms > 0 {
        parts.push(format!("最小间隔 {}s", fmt_ms(limits.min_interval_ms)));
    }
    format!(
        "按模型调用频率设置排队中（{}），约 {}s 后发起请求",
        parts.join("，"),
        fmt_ms(wait.as_millis() as u64)
    )
}

fn fmt_number(value: f64) -> String {
    if (value - value.round()).abs() < 1e-9 {
        format!("{}", value.round() as u64)
    } else {
        format!("{value}")
    }
}

/// Seconds with at most one decimal; whole seconds stay plain.
fn fmt_ms(ms: u64) -> String {
    if ms % 1_000 == 0 {
        format!("{}", ms / 1_000)
    } else {
        format!("{:.1}", ms as f64 / 1_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_limits_are_noop() {
        assert!(!ModelRateLimit::new(0, 0.0).enabled());
        let gate = Gate::default();
        assert_eq!(gate.ready_at(1_000, &ModelRateLimit::new(0, 0.0)), 1_000);
    }

    #[test]
    fn min_interval_spaces_starts() {
        let limits = ModelRateLimit::new(1_500, 0.0).with_target("t".into());
        let gate = Gate { last_start_ms: 10_000, ..Default::default() };
        assert_eq!(gate.ready_at(10_200, &limits), 11_500);
        assert_eq!(gate.ready_at(20_000, &limits), 20_000);
    }

    #[test]
    fn rpm_bucket_delays_past_budget() {
        // 2 rpm = one slot every 30s; a bucket already holding 2 starts waits.
        let limits = ModelRateLimit::new(0, 2.0).with_target("t".into());
        let gate = Gate { last_start_ms: 5_000, minute_start_ms: 5_000, used: 2.0 };
        assert_eq!(gate.ready_at(6_000, &limits), 35_000);
    }

    #[test]
    fn rpm_bucket_refills_after_a_minute() {
        let limits = ModelRateLimit::new(0, 2.0).with_target("t".into());
        let gate = Gate { last_start_ms: 5_000, minute_start_ms: 5_000, used: 2.0 };
        // 95s later: one minute's worth (2) aged out, nothing left to wait for.
        assert_eq!(gate.ready_at(100_000, &limits), 100_000);
    }

    #[test]
    fn targets_separate_models_and_keys() {
        let a = limits_for("https://x/v1/", "m", "k1", 1_000, 0.0);
        let b = limits_for("https://x/v1", "m", "k1", 1_000, 0.0);
        let c = limits_for("https://x/v1", "m2", "k1", 1_000, 0.0);
        let d = limits_for("https://x/v1", "m", "k2", 1_000, 0.0);
        assert_eq!(a.target, b.target);
        assert_ne!(a.target, c.target);
        assert_ne!(a.target, d.target);
        assert!(!a.target.contains("k1"), "raw key must not be kept");
    }
}
