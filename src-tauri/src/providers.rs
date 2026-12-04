use crate::util::{self, capitalize, find_bin, http_get, parse_iso, run, run_env};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const H5: i64 = 5 * 3600;
const WEEK: i64 = 7 * 86400;

/// For agy's background calls only (never for `agy update`). Without it, agy spawns its
/// own detached `--bg-updater`, which runs `agy --version` without a hidden console:
/// Windows then flashes an empty terminal window every ~15 minutes. agy compares the value
/// with exactly "true" (case-sensitive); "1" is ignored.
const AGY_QUIET: &[(&str, &str)] = &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")];

/// One limit window. `kind` is "5h" / "weekly" for windows that drive the rings,
/// anything else (e.g. "weekly-x" for per-model limits) is shown only in the popup.
#[derive(Serialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Win {
    pub label: String,
    pub kind: String,
    /// Percent remaining, 0..=100.
    pub left: f64,
    /// Unix seconds.
    pub resets_at: Option<i64>,
    pub window_secs: i64,
}

#[derive(Serialize, Clone, PartialEq)]
pub struct Group {
    pub name: Option<String>,
    pub windows: Vec<Win>,
}

#[derive(Serialize, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub limits_supported: bool,
    pub loading: bool,
    pub plan: Option<String>,
    pub groups: Vec<Group>,
    pub error: Option<String>,
    pub updated_at: Option<i64>,
    pub version: Option<String>,
    pub latest: Option<String>,
    pub update_available: bool,
    pub updating: bool,
    pub update_error: Option<String>,
}

pub struct Limits {
    pub plan: Option<String>,
    pub groups: Vec<Group>,
}

#[derive(Default)]
pub struct VersionInfo {
    pub current: Option<String>,
    pub latest: Option<String>,
}

impl VersionInfo {
    pub fn update_available(&self) -> bool {
        matches!((&self.latest, &self.current), (Some(l), Some(c)) if util::is_newer(l, c))
    }
}

pub fn initial() -> Vec<Provider> {
    [
        ("claude", "Claude", true),
        ("codex", "Codex", true),
        ("grok", "Grok", false),
        ("agy", "Antigravity", true),
    ]
    .iter()
    .map(|&(id, name, limits)| Provider {
        id: id.into(),
        name: name.into(),
        installed: find_bin(id).is_some(),
        limits_supported: limits,
        loading: true,
        ..Default::default()
    })
    .collect()
}

fn win(label: &str, kind: &str, left: f64, resets_at: Option<i64>, window_secs: i64) -> Win {
    Win {
        label: label.into(),
        kind: kind.into(),
        left: left.clamp(0.0, 100.0),
        resets_at,
        window_secs,
    }
}

/// None = this provider has no usage-limit source.
pub fn fetch_limits(id: &str) -> Option<Result<Limits, String>> {
    match id {
        "claude" => Some(claude()),
        "codex" => Some(codex()),
        "agy" => Some(agy()),
        _ => None,
    }
}

// ---------------------------------------------------------------- Claude Code

fn claude_creds() -> Result<Value, String> {
    let path = util::home().join(".claude").join(".credentials.json");
    if let Ok(b) = std::fs::read(&path) {
        return serde_json::from_slice(&b).map_err(|e| e.to_string());
    }
    #[cfg(target_os = "macos")]
    if let Ok(s) = run(
        std::path::Path::new("/usr/bin/security"),
        &["find-generic-password", "-s", "Claude Code-credentials", "-w"],
        Duration::from_secs(10),
    ) {
        return serde_json::from_str(s.trim()).map_err(|e| e.to_string());
    }
    Err("Claude Code sign-in not found. Run `claude` and log in.".into())
}

fn claude_expired(c: &Value) -> bool {
    c["claudeAiOauth"]["expiresAt"]
        .as_i64()
        .is_some_and(|e| e <= util::now() * 1000 + 60_000)
}

fn claude_plan(o: &Value) -> Option<String> {
    let tier = o["rateLimitTier"].as_str().unwrap_or("");
    for (k, v) in [("20x", "Max 20x"), ("5x", "Max 5x")] {
        if tier.contains(k) {
            return Some(v.into());
        }
    }
    o["subscriptionType"].as_str().map(capitalize)
}

fn claude() -> Result<Limits, String> {
    let mut creds = claude_creds()?;
    if claude_expired(&creds) {
        // Any authenticated CLI call lets Claude Code refresh its own token.
        if let Some(bin) = find_bin("claude") {
            let _ = run(&bin, &["auth", "status"], Duration::from_secs(30));
        }
        creds = claude_creds()?;
        if claude_expired(&creds) {
            return Err("Sign-in expired. Open Claude Code once to refresh it.".into());
        }
    }
    let o = &creds["claudeAiOauth"];
    let token = o["accessToken"].as_str().ok_or("No Claude access token found")?;
    let auth = format!("Bearer {token}");
    let (status, body) = http_get(
        "https://api.anthropic.com/api/oauth/usage",
        &[
            ("Authorization", auth.as_str()),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("User-Agent", "aiusage-widget/0.1"),
        ],
    )?;
    match status {
        200 => {}
        401 | 403 => return Err("Not authorized. Open Claude Code once to refresh sign-in.".into()),
        429 => return Err("Usage API rate-limited; will retry.".into()),
        s => return Err(format!("Usage API returned HTTP {s}")),
    }
    let v: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let wins = claude_limits(&v).unwrap_or_else(|| claude_legacy(&v));
    Ok(Limits {
        plan: claude_plan(o),
        groups: vec![Group { name: None, windows: wins }],
    })
}

/// `limits[]`: session, weekly_all and per-model weekly_scoped entries (e.g. Fable).
fn claude_limits(v: &Value) -> Option<Vec<Win>> {
    let mut wins = Vec::new();
    for l in v["limits"].as_array()? {
        let Some(used) = l["percent_precise"].as_f64().or_else(|| l["percent"].as_f64()) else { continue };
        let reset = l["resets_at"].as_str().and_then(parse_iso);
        let (label, kind, secs) = match l["kind"].as_str().unwrap_or("") {
            "session" => ("5-hour".to_string(), "5h", H5),
            "weekly_all" => ("Weekly".to_string(), "weekly", WEEK),
            other => {
                let scope = &l["scope"];
                let name = scope["model"]["display_name"]
                    .as_str()
                    .or_else(|| scope["surface"]["display_name"].as_str())
                    .or_else(|| scope["surface"].as_str())
                    .map(String::from)
                    .unwrap_or_else(|| capitalize(&other.replace('_', " ")));
                let weekly = l["group"].as_str() == Some("weekly") || other.starts_with("weekly");
                if weekly {
                    (format!("{name} weekly"), "weekly-x", WEEK)
                } else {
                    (name, "other", 0)
                }
            }
        };
        wins.push(win(&label, kind, 100.0 - used, reset, secs));
    }
    // Main windows first, then the per-model ones.
    wins.sort_by_key(|w| match w.kind.as_str() {
        "5h" => 0,
        "weekly" => 1,
        _ => 2,
    });
    (!wins.is_empty()).then_some(wins)
}

/// Older response shape: `five_hour`, `seven_day`, `seven_day_<model>`.
fn claude_legacy(v: &Value) -> Vec<Win> {
    let mut wins = Vec::new();
    let mut push = |key: &str, label: String, kind: &str, secs: i64| {
        if let Some(u) = v[key]["utilization"].as_f64() {
            let reset = v[key]["resets_at"].as_str().and_then(parse_iso);
            wins.push(win(&label, kind, 100.0 - u, reset, secs));
        }
    };
    push("five_hour", "5-hour".into(), "5h", H5);
    push("seven_day", "Weekly".into(), "weekly", WEEK);
    if let Some(obj) = v.as_object() {
        for k in obj.keys() {
            if let Some(rest) = k.strip_prefix("seven_day_") {
                let label = format!("{} weekly", capitalize(&rest.replace('_', " ")));
                push(k, label, "weekly-x", WEEK);
            }
        }
    }
    wins
}

// ---------------------------------------------------------------- Codex

fn window_label(mins: i64) -> String {
    match mins {
        300 => "5-hour".into(),
        10080 => "Weekly".into(),
        m if m % 1440 == 0 => format!("{}-day", m / 1440),
        m if m % 60 == 0 => format!("{}-hour", m / 60),
        m => format!("{m}-min"),
    }
}

fn codex_wins(l: &Value, extra: bool) -> Vec<Win> {
    let mut out = Vec::new();
    for (i, key) in ["primary", "secondary"].iter().enumerate() {
        let w = &l[*key];
        let Some(used) = w["usedPercent"].as_f64() else { continue };
        let mins = w["windowDurationMins"].as_i64().unwrap_or(if i == 0 { 300 } else { 10080 });
        let kind = match (mins, i) {
            (300, _) | (_, 0) => "5h",
            _ => "weekly",
        };
        let kind = if extra { format!("{kind}-x") } else { kind.to_string() };
        out.push(win(&window_label(mins), &kind, 100.0 - used, w["resetsAt"].as_i64(), mins * 60));
    }
    out
}

/// Asks a short-lived `codex app-server` for live rate limits over JSON-RPC (stdio).
fn codex() -> Result<Limits, String> {
    let bin = find_bin("codex").ok_or("codex not found")?;
    let mut child = util::command(&bin)
        .arg("app-server")
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut send = |v: Value| {
        let _ = writeln!(stdin, "{v}");
        let _ = stdin.flush();
    };
    send(json!({"id": 1, "method": "initialize",
                "params": {"clientInfo": {"name": "aiusage", "version": env!("CARGO_PKG_VERSION")}}}));

    let deadline = Instant::now() + Duration::from_secs(45);
    let result = loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        let Ok(line) = rx.recv_timeout(wait) else {
            break Err("codex app-server did not answer".to_string());
        };
        let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
        match m["id"].as_i64() {
            Some(1) => {
                send(json!({"method": "initialized"}));
                send(json!({"id": 2, "method": "account/rateLimits/read"}));
            }
            Some(2) => {
                break match m.get("error") {
                    Some(e) => Err(e["message"].as_str().unwrap_or("codex error").to_string()),
                    None => Ok(m["result"].clone()),
                }
            }
            _ => {}
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    let r = result?;

    let main = &r["rateLimits"];
    let main_id = main["limitId"].as_str().unwrap_or("codex");
    let mut groups = vec![Group { name: None, windows: codex_wins(main, false) }];
    if let Some(by_id) = r["rateLimitsByLimitId"].as_object() {
        for (k, l) in by_id {
            if k == main_id {
                continue;
            }
            let w = codex_wins(l, true);
            if !w.is_empty() {
                let name = l["limitName"].as_str().unwrap_or(k).to_string();
                groups.push(Group { name: Some(name), windows: w });
            }
        }
    }
    let plan = main["planType"]
        .as_str()
        .filter(|p| *p != "unknown")
        .map(|p| capitalize(&p.replace('_', " ")));
    Ok(Limits { plan, groups })
}

// ---------------------------------------------------------------- Antigravity

fn agy() -> Result<Limits, String> {
    let bin = find_bin("agy").ok_or("agy not found")?;
    let out = run_env(&bin, &["usage", "--json"], AGY_QUIET, Duration::from_secs(45))?;
    let v: Value =
        serde_json::from_str(out.trim()).map_err(|_| "Unexpected `agy usage` output".to_string())?;
    if let Some(s) = v["status"].as_str() {
        if s != "SUCCESS" {
            return Err(format!("agy usage: {s}"));
        }
    }
    let groups = v["command"]["data"]["groups"]
        .as_array()
        .ok_or("agy usage returned no limit groups")?
        .iter()
        .map(|g| {
            let mut windows: Vec<Win> = g["buckets"]
                .as_array()
                .map(|bs| {
                    bs.iter()
                        .filter_map(|b| {
                            let frac = b["remaining_fraction"].as_f64()?;
                            let (label, kind, secs) = match b["window"].as_str()? {
                                "5h" => ("5-hour", "5h", H5),
                                "weekly" => ("Weekly", "weekly", WEEK),
                                other => (other, "other", 0),
                            };
                            // An unused bucket reports the epoch as its reset time.
                            let reset = b["reset_time"].as_str().and_then(parse_iso).filter(|&t| t > 0);
                            Some(win(label, kind, frac * 100.0, reset, secs))
                        })
                        .collect()
                })
                .unwrap_or_default();
            // Shortest window first, like the other providers.
            windows.sort_by_key(|w| if w.window_secs == 0 { i64::MAX } else { w.window_secs });
            Group { name: g["name"].as_str().map(String::from), windows }
        })
        .collect::<Vec<_>>();
    // Only the Gemini quota is of interest; the other model groups are hidden.
    let is_gemini = |g: &Group| g.name.as_deref().is_some_and(|n| n.to_lowercase().contains("gemini"));
    let groups = if groups.iter().any(is_gemini) {
        groups.into_iter().filter(is_gemini).collect()
    } else {
        groups
    };
    Ok(Limits { plan: None, groups })
}

// ---------------------------------------------------------------- versions & updates

fn local_version(bin: &std::path::Path, envs: &[(&str, &str)]) -> Option<String> {
    run_env(bin, &["--version"], envs, Duration::from_secs(20))
        .ok()
        .and_then(|s| util::extract_version(&s))
}

fn npm_dist_tag(pkg: &str, tag: &str) -> Option<String> {
    let url = format!("https://registry.npmjs.org/-/package/{}/dist-tags", pkg.replace('/', "%2f"));
    let (status, body) = http_get(&url, &[]).ok()?;
    if status != 200 {
        return None;
    }
    let v: Value = serde_json::from_str(&body).ok()?;
    v[tag].as_str().map(String::from)
}

/// Claude Code's own update channel ("latest" or "stable").
fn claude_channel() -> String {
    std::fs::read(util::home().join(".claude").join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["autoUpdatesChannel"].as_str().map(String::from))
        .unwrap_or_else(|| "latest".into())
}

pub fn fetch_version(id: &str) -> VersionInfo {
    let Some(bin) = find_bin(id) else { return VersionInfo::default() };
    match id {
        "claude" => VersionInfo {
            current: local_version(&bin, &[]),
            latest: npm_dist_tag("@anthropic-ai/claude-code", &claude_channel()),
        },
        "codex" => VersionInfo {
            current: local_version(&bin, &[]),
            latest: npm_dist_tag("@openai/codex", "latest"),
        },
        "grok" => {
            let check = run(&bin, &["update", "--check", "--json"], Duration::from_secs(60))
                .ok()
                .and_then(|o| serde_json::from_str::<Value>(o.trim()).ok());
            match check {
                Some(v) => VersionInfo {
                    current: v["currentVersion"].as_str().map(String::from),
                    latest: v["latestVersion"].as_str().map(String::from),
                },
                None => VersionInfo { current: local_version(&bin, &[]), latest: None },
            }
        }
        // agy has no update-check command; only show the installed version.
        "agy" => VersionInfo { current: local_version(&bin, AGY_QUIET), latest: None },
        _ => VersionInfo { current: local_version(&bin, &[]), latest: None },
    }
}

pub fn run_update(id: &str) -> Result<(), String> {
    let bin = find_bin(id).ok_or_else(|| format!("{id} not found"))?;
    run(&bin, &["update"], Duration::from_secs(600)).map(|_| ())
}
