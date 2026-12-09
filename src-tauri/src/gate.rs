//! Activity gating: decides whether a provider's CLI is worth calling this cycle.
//!
//! Spawning `agy usage` costs seconds of wall time and a burst of child processes, and even
//! a plain HTTPS request is wasted when nothing moved: the numbers only change when the
//! harness is used (or a window resets). So each provider gets a cheap "activity signature"
//! (newest mtime of its local session data); when it hasn't changed and the last data is
//! fresh enough, the call is skipped. A max age keeps usage from other machines / the web
//! from going stale forever. A provider that keeps failing is retried less and less often.

use crate::util;
use std::path::PathBuf;

/// How often a provider may / must be fetched, in seconds.
#[derive(Clone, Copy)]
pub struct Policy {
    /// Never fetch more often than this, even with activity.
    pub min_interval: i64,
    /// Always fetch once the last good data is this old.
    pub max_age: i64,
}

/// No gating: fetch every cycle.
const ALWAYS: Policy = Policy { min_interval: 0, max_age: 0 };

/// A failed fetch is retried after this long; every further failure doubles the wait.
const RETRY_BASE: i64 = 60;
const RETRY_MAX: i64 = 15 * 60;

/// A failed version check (offline, a release server down) is retried after this long
/// instead of at the next hourly check.
const VERSION_RETRY: i64 = 10 * 60;

pub fn policy(id: &str) -> Policy {
    match id {
        // A cheap HTTPS GET, and Claude usage on claude.ai / desktop / mobile leaves no
        // local trace, so it stays on the normal refresh interval.
        "claude" => ALWAYS,
        "codex" => Policy { min_interval: 0, max_age: 15 * 60 },
        // One weekly pool shared with grok.com, which leaves no local trace either, but it
        // moves slowly: a look every 15 minutes is plenty when the CLI isn't in use.
        "grok" => Policy { min_interval: 0, max_age: 15 * 60 },
        // `agy usage` boots a language server and the user's MCP servers each time.
        "agy" => Policy { min_interval: 6 * 60, max_age: 30 * 60 },
        _ => ALWAYS,
    }
}

/// Newest mtime (ms) of the local data the harness writes while it's being used, plus its
/// sign-in file: a new login is the one thing that can fix a failing fetch right away.
/// `None` when there is nothing to look at (gating then relies on `max_age`).
pub fn activity(id: &str) -> Option<u64> {
    let h = util::home();
    let (paths, depth): (Vec<PathBuf>, u32) = match id {
        // Never gated (see `policy`); the signature only ends a failure backoff early.
        "claude" => (vec![util::claude_home().join(".credentials.json")], 0),
        // sessions/YYYY/MM/DD/rollout-*.jsonl; reading the limits doesn't write here.
        "codex" => {
            let base = util::codex_home();
            (vec![base.join("sessions"), base.join("auth.json")], 4)
        }
        // sessions/<cwd>/<session id>/*.jsonl
        "grok" => {
            let g = h.join(".grok");
            (vec![g.join("sessions"), g.join("auth.json")], 3)
        }
        // One .db per conversation. `agy usage` doesn't touch these (its logs and summary
        // db live elsewhere), the CLI and the Antigravity app do.
        "agy" => {
            let g = h.join(".gemini");
            let mut v = Vec::new();
            for app in ["antigravity-cli", "antigravity"] {
                v.push(g.join(app).join("conversations"));
                v.push(g.join(app).join("implicit"));
            }
            (v, 1)
        }
        _ => return None,
    };
    util::newest_mtime(&paths, depth)
}

#[derive(Default)]
pub struct Gate {
    last_try: Option<i64>,
    last_ok: Option<i64>,
    ok: bool,
    /// Failed tries in a row.
    fails: u32,
    /// Activity signature at the last good fetch.
    sig: Option<u64>,
    /// Activity signature at the last try, good or not.
    tried_sig: Option<u64>,
    /// Earliest reset time (unix s) still in the future at the last good fetch.
    next_reset: Option<i64>,
    /// When to retry the version check that failed last.
    version_retry: Option<i64>,
}

impl Gate {
    /// Should the provider be fetched now? `sig` is the current activity signature.
    pub fn due(&self, now: i64, sig: Option<u64>, p: Policy, force: bool) -> bool {
        if force {
            return true;
        }
        let Some(tried) = self.last_try else { return true };
        if now - tried < p.min_interval {
            return false;
        }
        if !self.ok {
            // Retry on the next cycle, then back off while it keeps failing (signed out,
            // rate-limited, offline). Local activity since the failed try, such as a new
            // sign-in, is worth an immediate retry.
            let wait = (RETRY_BASE << self.fails.saturating_sub(1).min(4)).min(RETRY_MAX);
            return sig != self.tried_sig || now - tried >= wait;
        }
        if self.last_ok.is_none_or(|t| now - t >= p.max_age) {
            return true;
        }
        if self.next_reset.is_some_and(|r| r <= now) {
            return true; // a window rolled over; fetch the fresh numbers
        }
        sig != self.sig
    }

    /// Never tried: a provider that was just added to the widget.
    pub fn is_new(&self) -> bool {
        self.last_try.is_none()
    }

    /// A failed version check is due for its retry.
    pub fn version_due(&self, now: i64) -> bool {
        self.version_retry.is_some_and(|t| t <= now)
    }

    pub fn record_version(&mut self, now: i64, ok: bool) {
        self.version_retry = (!ok).then_some(now + VERSION_RETRY);
    }

    pub fn record(&mut self, now: i64, sig: Option<u64>, ok: bool, next_reset: Option<i64>) {
        self.last_try = Some(now);
        self.tried_sig = sig;
        self.ok = ok;
        self.fails = if ok { 0 } else { self.fails.saturating_add(1) };
        if ok {
            self.last_ok = Some(now);
            self.sig = sig;
            self.next_reset = next_reset;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: Policy = Policy { min_interval: 360, max_age: 1800 };

    fn fetched(at: i64, sig: Option<u64>, next_reset: Option<i64>) -> Gate {
        let mut g = Gate::default();
        g.record(at, sig, true, next_reset);
        g
    }

    #[test]
    fn first_fetch_and_force() {
        assert!(Gate::default().due(0, None, P, false));
        let g = fetched(1000, Some(5), None);
        assert!(g.due(1001, Some(5), P, true), "refresh-now always fetches");
    }

    #[test]
    fn skips_without_activity_until_max_age() {
        let g = fetched(1000, Some(5), None);
        assert!(!g.due(1000 + 600, Some(5), P, false));
        assert!(!g.due(1000 + 1799, Some(5), P, false));
        assert!(g.due(1000 + 1800, Some(5), P, false));
        // No local data at all: same, only max age applies.
        let g = fetched(1000, None, None);
        assert!(!g.due(1600, None, P, false));
        assert!(g.due(2800, None, P, false));
    }

    #[test]
    fn activity_fetches_but_respects_min_interval() {
        let g = fetched(1000, Some(5), None);
        assert!(!g.due(1000 + 359, Some(9), P, false));
        assert!(g.due(1000 + 360, Some(9), P, false));
        assert!(g.due(1000 + 360, None, P, false), "data disappeared counts as change");
    }

    #[test]
    fn window_reset_triggers_fetch() {
        let g = fetched(1000, Some(5), Some(1500));
        assert!(!g.due(1400, Some(5), P, false));
        assert!(g.due(1500, Some(5), P, false));
    }

    #[test]
    fn failures_retry_and_keep_last_good_state() {
        let mut g = fetched(1000, Some(5), None);
        g.record(2000, Some(7), false, None);
        assert!(!g.due(2100, Some(5), P, false), "min interval after a failed try");
        assert!(g.due(2400, Some(5), P, false));
        assert_eq!(g.sig, Some(5));
    }

    #[test]
    fn failures_back_off_until_activity_or_success() {
        let mut g = Gate::default();
        g.record(0, Some(1), false, None);
        assert!(!g.due(59, Some(1), ALWAYS, false));
        assert!(g.due(60, Some(1), ALWAYS, false), "first retry comes quickly");
        g.record(60, Some(1), false, None);
        assert!(!g.due(60 + 119, Some(1), ALWAYS, false));
        assert!(g.due(60 + 120, Some(1), ALWAYS, false));
        for _ in 0..20 {
            g.record(1000, Some(1), false, None);
        }
        assert!(!g.due(1000 + RETRY_MAX - 1, Some(1), ALWAYS, false));
        assert!(g.due(1000 + RETRY_MAX, Some(1), ALWAYS, false), "the wait is capped");
        assert!(g.due(1001, Some(2), ALWAYS, false), "local activity ends the backoff");
        assert!(g.due(1001, Some(1), ALWAYS, true), "so does refresh-now");
        g.record(2000, Some(1), true, None);
        g.record(2100, Some(1), false, None);
        assert!(g.due(2160, Some(1), ALWAYS, false), "a success resets the backoff");
    }

    #[test]
    fn failed_version_check_retried_early() {
        let mut g = Gate::default();
        assert!(!g.version_due(0));
        g.record_version(1000, false);
        assert!(!g.version_due(1000 + VERSION_RETRY - 1));
        assert!(g.version_due(1000 + VERSION_RETRY));
        g.record_version(2000, true);
        assert!(!g.version_due(i64::MAX), "a good check ends the retries");
    }

    #[test]
    fn ungated_policy_always_fetches() {
        let g = fetched(1000, None, None);
        assert!(g.due(1000, None, ALWAYS, false));
    }
}
