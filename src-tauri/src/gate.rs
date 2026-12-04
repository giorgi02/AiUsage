//! Activity gating: decides whether a provider's CLI is worth calling this cycle.
//!
//! Spawning `codex app-server` or `agy usage` costs seconds of wall time and a burst of
//! child processes, but their numbers only move when the harness is used (or a window
//! resets). So each provider gets a cheap "activity signature" (newest mtime of its local
//! session data); when it hasn't changed and the last data is fresh enough, the call is
//! skipped. A max age keeps usage from other machines / the web from going stale forever.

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

pub fn policy(id: &str) -> Policy {
    match id {
        // A cheap HTTPS GET, and Claude usage on claude.ai / desktop / mobile leaves no
        // local trace, so it stays on the normal refresh interval.
        "claude" => ALWAYS,
        "codex" => Policy { min_interval: 0, max_age: 30 * 60 },
        // `agy usage` boots a language server and the user's MCP servers each time.
        "agy" => Policy { min_interval: 6 * 60, max_age: 30 * 60 },
        _ => ALWAYS,
    }
}

/// Newest mtime (ms) of the local data the harness writes while it's being used.
/// `None` when there is nothing to look at (gating then relies on `max_age`).
pub fn activity(id: &str) -> Option<u64> {
    let h = util::home();
    let (dirs, depth): (Vec<PathBuf>, u32) = match id {
        // sessions/YYYY/MM/DD/rollout-*.jsonl; `codex app-server` itself doesn't write here.
        "codex" => {
            let base = std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| h.join(".codex"));
            (vec![base.join("sessions")], 4)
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
    util::newest_mtime(&dirs, depth)
}

#[derive(Default)]
pub struct Gate {
    last_try: Option<i64>,
    last_ok: Option<i64>,
    ok: bool,
    sig: Option<u64>,
    /// Earliest reset time (unix s) still in the future at the last good fetch.
    next_reset: Option<i64>,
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
            return true; // retry failures on the normal cadence
        }
        if self.last_ok.is_none_or(|t| now - t >= p.max_age) {
            return true;
        }
        if self.next_reset.is_some_and(|r| r <= now) {
            return true; // a window rolled over; fetch the fresh numbers
        }
        sig != self.sig
    }

    pub fn record(&mut self, now: i64, sig: Option<u64>, ok: bool, next_reset: Option<i64>) {
        self.last_try = Some(now);
        self.ok = ok;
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
    fn ungated_policy_always_fetches() {
        let g = fetched(1000, None, None);
        assert!(g.due(1000, None, ALWAYS, false));
    }
}
