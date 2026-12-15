use crate::util::{self, capitalize, find_bin, http_get, parse_iso, run, run_env};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const H5: i64 = 5 * 3600;
const DAY: i64 = 86400;
const WEEK: i64 = 7 * DAY;

const USER_AGENT: &str = concat!("aiusage-widget/", env!("CARGO_PKG_VERSION"));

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
    /// Picked by the user for the widget (see [`apply_agents`]).
    pub enabled: bool,
    pub limits_supported: bool,
    pub loading: bool,
    pub plan: Option<String>,
    pub groups: Vec<Group>,
    pub error: Option<String>,
    pub updated_at: Option<i64>,
    pub version: Option<String>,
    pub latest: Option<String>,
    /// The last check for a newer version failed (e.g. a release server changed).
    pub version_error: Option<String>,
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
    /// Why the newest version couldn't be found out (shown in the popup).
    pub error: Option<String>,
}

impl VersionInfo {
    fn new(current: Option<String>, latest: Result<String, String>) -> Self {
        let (latest, error) = match latest {
            Ok(l) => (Some(l), None),
            Err(e) => (None, Some(e)),
        };
        VersionInfo { current, latest, error }
    }

    #[cfg(test)]
    pub fn update_available(&self) -> bool {
        update_available(self.latest.as_deref(), self.current.as_deref())
    }
}

/// Is `latest` newer than the installed `current`? Unknown either way: no.
pub fn update_available(latest: Option<&str>, current: Option<&str>) -> bool {
    matches!((latest, current), (Some(l), Some(c)) if util::is_newer(l, c))
}

/// Every supported harness, in the default order.
const ALL: [(&str, &str); 4] = [("claude", "Claude"), ("codex", "Codex"), ("grok", "Grok"), ("agy", "Antigravity")];

pub fn initial() -> Vec<Provider> {
    ALL.iter()
        .map(|&(id, name)| Provider {
            id: id.into(),
            name: name.into(),
            installed: find_bin(id).is_some(),
            limits_supported: has_limits(id),
            loading: true,
            ..Default::default()
        })
        .collect()
}

/// The known ids of `ids`, each once, in the given order.
pub fn sanitize_agents(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if ALL.iter().any(|&(k, _)| k == id) && !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// Marks the agents the user picked for the widget and puts them first, in the chosen
/// order; the rest follow in the default order. `None` (never configured): the installed ones.
pub fn apply_agents(list: &mut [Provider], agents: Option<&[String]>) {
    for p in list.iter_mut() {
        p.enabled = match agents {
            Some(a) => a.contains(&p.id),
            None => p.installed,
        };
    }
    list.sort_by_key(|p| {
        let chosen = agents.and_then(|a| a.iter().position(|x| *x == p.id));
        let default = ALL.iter().position(|&(k, _)| k == p.id);
        (chosen.unwrap_or(usize::MAX), default.unwrap_or(usize::MAX))
    });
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

/// Whether a usage-limit source exists for this provider (see [`fetch_limits`]).
pub fn has_limits(id: &str) -> bool {
    matches!(id, "claude" | "codex" | "grok" | "agy")
}

pub fn fetch_limits(id: &str) -> Result<Limits, String> {
    match id {
        "claude" => claude(),
        "codex" => codex(),
        "grok" => grok(),
        "agy" => agy(),
        _ => Err(format!("{id} has no usage-limit source")),
    }
}

fn bad_status(status: u16) -> String {
    match status {
        429 => "Usage API rate-limited; will retry.".into(),
        s => format!("Usage API returned HTTP {s}"),
    }
}

// ---------------------------------------------------------------- Claude Code

fn claude_dir() -> PathBuf {
    util::claude_home()
}

fn read_json(path: &Path) -> Result<Value, String> {
    let b = std::fs::read(path).map_err(|e| e.to_string())?;
    serde_json::from_slice(&b).map_err(|e| e.to_string())
}

/// The sign-in, and whether it came from the plaintext file (the only store the widget
/// writes back to; the macOS Keychain is left to Claude Code).
fn claude_creds() -> Result<(Value, bool), String> {
    let path = claude_dir().join(".credentials.json");
    if path.is_file() {
        return read_json(&path).map(|v| (v, true));
    }
    #[cfg(target_os = "macos")]
    if let Ok(s) = run(
        std::path::Path::new("/usr/bin/security"),
        &["find-generic-password", "-s", "Claude Code-credentials", "-w"],
        Duration::from_secs(10),
    ) {
        return serde_json::from_str(s.trim()).map(|v| (v, false)).map_err(|e| e.to_string());
    }
    Err("Claude Code sign-in not found. Run `claude` and log in.".into())
}

fn now_ms() -> i64 {
    util::now() * 1000
}

fn claude_expired(c: &Value) -> bool {
    c["claudeAiOauth"]["expiresAt"].as_i64().is_some_and(|e| e <= now_ms() + 60_000)
}

const CLAUDE_EXPIRED: &str = "Sign-in expired. Open Claude Code once to refresh it.";
const CLAUDE_SIGNED_OUT: &str = "Claude sign-in ended. Run `claude` and log in again.";
/// Claude Code's own OAuth client and token endpoint (`TOKEN_URL`, `CLIENT_ID` in its source).
const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// The usage endpoint behind Claude Code's `/usage` (undocumented).
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// `host` of `scheme://host[:port]/…`.
fn url_host(url: &str) -> &str {
    let authority = url.split('/').nth(2).unwrap_or(url);
    authority.split(':').next().unwrap_or(authority)
}

/// Claude Code's refresh locks, taken the way it takes them (proper-lockfile: a directory
/// whose creation is the lock, stale once its mtime is 60 s old): `~/.claude/.oauth_refresh.lock`
/// and the legacy `<realpath of ~/.claude>.lock`. Released on drop.
struct ClaudeLock(Vec<PathBuf>);

impl ClaudeLock {
    const STALE: Duration = Duration::from_secs(60);
    /// Claude Code holds them for one token request (~1 s); waiting longer isn't worth it.
    const WAIT: Duration = Duration::from_secs(10);

    fn acquire(dir: &Path) -> Result<Self, String> {
        let legacy = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let mut legacy = legacy.into_os_string();
        legacy.push(".lock");
        let mut held = ClaudeLock(Vec::new());
        let start = Instant::now();
        for p in [dir.join(".oauth_refresh.lock"), PathBuf::from(legacy)] {
            loop {
                match std::fs::create_dir(&p) {
                    Ok(()) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        let age = std::fs::metadata(&p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                        if age.is_some_and(|a| a > Self::STALE) {
                            let _ = std::fs::remove_dir(&p);
                            continue;
                        }
                        if start.elapsed() > Self::WAIT {
                            return Err("Claude Code is renewing its sign-in; will retry.".into());
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    Err(e) => return Err(format!("Can't lock the Claude sign-in: {e}")),
                }
            }
            held.0.push(p);
        }
        Ok(held)
    }
}

impl Drop for ClaudeLock {
    fn drop(&mut self) {
        for p in self.0.iter().rev() {
            let _ = std::fs::remove_dir(p);
        }
    }
}

/// Renews an expired sign-in the way Claude Code does. Only Claude Code renews it otherwise,
/// and only while it's used, so after a night off (the token lasts ~8 h) the widget would
/// wait for the next `claude` run. Refresh tokens rotate (a used one is dead), so this
/// follows Claude Code's rules or it would sign Claude Code out:
/// - hold its refresh locks, so a Claude Code refreshing at the same moment waits;
/// - re-read the file under the lock: a new access token means someone already renewed it;
/// - save only if the file still holds the refresh token that was sent (its CAS save).
///
/// A running Claude Code picks the new token up from the file (it re-reads on expiry).
fn claude_refresh(path: &Path, stale_access: &str, token_url: &str) -> Result<Value, String> {
    // Before the lock: waiting for Wi-Fi after a wake must not keep it held.
    util::wait_online(url_host(token_url))?;
    let _lock = ClaudeLock::acquire(path.parent().unwrap_or(path))?;
    let creds = read_json(path)?;
    let o = &creds["claudeAiOauth"];
    if o["accessToken"].as_str().is_some_and(|t| t != stale_access) {
        return Ok(creds);
    }
    let refresh = o["refreshToken"].as_str().filter(|t| !t.is_empty()).ok_or(CLAUDE_EXPIRED)?;
    if o["refreshTokenExpiresAt"].as_i64().is_some_and(|e| e <= now_ms()) {
        return Err(CLAUDE_SIGNED_OUT.into());
    }
    // A sign-in made for another client isn't the widget's to renew.
    if o["clientId"].as_str().is_some_and(|c| c != CLAUDE_CLIENT_ID) {
        return Err(CLAUDE_EXPIRED.into());
    }
    let mut req = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh,
        "client_id": CLAUDE_CLIENT_ID,
    });
    let scopes: Vec<&str> = o["scopes"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    if !scopes.is_empty() {
        req["scope"] = scopes.join(" ").into();
    }
    let (status, body) = util::http_post(token_url, &req.to_string(), &[("User-Agent", USER_AGENT)])?;
    match status {
        200 => {}
        400 | 401 | 403 => return Err(CLAUDE_SIGNED_OUT.into()),
        s => return Err(format!("Claude sign-in renewal returned HTTP {s}; will retry.")),
    }
    let resp: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    // CAS: the file may have changed since (a Claude Code that ignored the lock, a new login).
    let mut fresh = read_json(path)?;
    match fresh["claudeAiOauth"]["refreshToken"].as_str() {
        Some(t) if t == refresh || t.is_empty() => {}
        _ => return Ok(fresh),
    }
    claude_apply_refresh(&mut fresh["claudeAiOauth"], &resp, now_ms())?;
    write_atomic(path, &serde_json::to_vec(&fresh).map_err(|e| e.to_string())?)?;
    Ok(fresh)
}

/// Puts a token response into `claudeAiOauth`, as Claude Code saves it.
fn claude_apply_refresh(o: &mut Value, resp: &Value, now_ms: i64) -> Result<(), String> {
    let access = resp["access_token"].as_str().ok_or("Token response without access_token")?;
    let expires_in = resp["expires_in"].as_i64().ok_or("Token response without expires_in")?;
    o["accessToken"] = access.into();
    o["expiresAt"] = (now_ms + expires_in * 1000).into();
    if let Some(r) = resp["refresh_token"].as_str() {
        o["refreshToken"] = r.into();
    }
    if let Some(s) = resp["refresh_token_expires_in"].as_i64() {
        o["refreshTokenExpiresAt"] = (now_ms + s * 1000).into();
    }
    if let Some(s) = resp["scope"].as_str().filter(|s| !s.trim().is_empty()) {
        o["scopes"] = s.split_whitespace().collect::<Vec<_>>().into();
    }
    Ok(())
}

/// Replaces `path` via a temp file + rename, so a reader never sees half a file. The new
/// refresh token exists nowhere else, so a failed rename falls back to a plain write.
fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".aiusage-tmp");
    let tmp = PathBuf::from(tmp);
    if std::fs::write(&tmp, data).is_ok() {
        // The rename puts the temp file's permissions in place: keep the sign-in private
        // (Claude Code saves it as 0600) instead of the umask default.
        #[cfg(unix)]
        if let Ok(m) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(&tmp, m.permissions());
        }
        for _ in 0..5 {
            if std::fs::rename(&tmp, path).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = std::fs::remove_file(&tmp);
    }
    std::fs::write(path, data).map_err(|e| format!("Couldn't save the renewed Claude sign-in: {e}"))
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
    let (mut creds, in_file) = claude_creds()?;
    if claude_expired(&creds) {
        if !in_file {
            return Err(CLAUDE_EXPIRED.into());
        }
        let stale = creds["claudeAiOauth"]["accessToken"].as_str().unwrap_or("").to_string();
        creds = claude_refresh(&claude_dir().join(".credentials.json"), &stale, CLAUDE_TOKEN_URL)?;
        if claude_expired(&creds) {
            return Err(CLAUDE_EXPIRED.into());
        }
    }
    let o = &creds["claudeAiOauth"];
    let token = o["accessToken"].as_str().ok_or("No Claude access token found")?;
    Ok(Limits {
        plan: claude_plan(o),
        groups: vec![Group { name: None, windows: claude_usage(CLAUDE_USAGE_URL, token)? }],
    })
}

fn claude_usage(url: &str, token: &str) -> Result<Vec<Win>, String> {
    let auth = format!("Bearer {token}");
    let (status, body) = http_get(
        url,
        &[
            ("Authorization", auth.as_str()),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("User-Agent", USER_AGENT),
        ],
    )?;
    match status {
        200 => {}
        401 | 403 => return Err("Not authorized. Open Claude Code once to refresh sign-in.".into()),
        s => return Err(bad_status(s)),
    }
    let v: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let wins = claude_limits(&v).unwrap_or_else(|| claude_legacy(&v));
    // Neither known shape: say so, rather than show empty rings as a good fetch.
    if wins.is_empty() {
        return Err("Unexpected Claude usage response".into());
    }
    Ok(wins)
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

/// Where one rate-limit window lives in each of Codex's two sources.
struct CodexShape {
    windows: [&'static str; 2],
    used: &'static str,
    /// Window length field and how many seconds one unit of it is.
    length: (&'static str, i64),
    reset: &'static str,
}

const CODEX_HTTP: CodexShape = CodexShape {
    windows: ["primary_window", "secondary_window"],
    used: "used_percent",
    length: ("limit_window_seconds", 1),
    reset: "reset_at",
};

const CODEX_RPC: CodexShape = CodexShape {
    windows: ["primary", "secondary"],
    used: "usedPercent",
    length: ("windowDurationMins", 60),
    reset: "resetsAt",
};

fn codex_wins(l: &Value, shape: &CodexShape, extra: bool) -> Vec<Win> {
    let mut out = Vec::new();
    for (i, key) in shape.windows.iter().enumerate() {
        let w = &l[*key];
        let Some(used) = w[shape.used].as_f64() else { continue };
        let secs = match w[shape.length.0].as_i64() {
            Some(n) => n * shape.length.1,
            None if i == 0 => H5,
            None => WEEK,
        };
        // Up to a day counts as the short ring, anything longer as the weekly one (a plan
        // with a single weekly window reports it as "primary").
        let kind = if secs <= DAY { "5h" } else { "weekly" };
        let kind = if extra { format!("{kind}-x") } else { kind.to_string() };
        out.push(win(&window_label(secs / 60), &kind, 100.0 - used, w[shape.reset].as_i64(), secs));
    }
    out
}

fn codex_plan(v: &Value) -> Option<String> {
    v.as_str().filter(|p| *p != "unknown").map(|p| capitalize(&p.replace('_', " ")))
}

/// One HTTPS GET with Codex's own sign-in is all it takes. The app-server (seconds of
/// start-up, a 58 MB process) only steps in when that can't answer: it also renews an
/// expired token, so the next read is cheap again.
fn codex() -> Result<Limits, String> {
    match codex_http()? {
        Some(l) => Ok(l),
        None => codex_app_server(),
    }
}

/// The endpoint Codex itself reads its limits from. `Ok(None)`: not answerable this way
/// (no ChatGPT sign-in, token rejected, unknown response shape). `Err`: the network failed,
/// which the app-server couldn't work around either.
fn codex_http() -> Result<Option<Limits>, String> {
    codex_http_at(CODEX_USAGE_URL, &util::codex_home().join("auth.json"))
}

const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

fn codex_http_at(url: &str, auth_path: &Path) -> Result<Option<Limits>, String> {
    let Ok(bytes) = std::fs::read(auth_path) else { return Ok(None) };
    let Ok(auth) = serde_json::from_slice::<Value>(&bytes) else { return Ok(None) };
    let tokens = &auth["tokens"];
    let (Some(token), Some(account)) = (tokens["access_token"].as_str(), tokens["account_id"].as_str())
    else {
        return Ok(None);
    };
    let bearer = format!("Bearer {token}");
    let (status, body) = http_get(
        url,
        &[("Authorization", bearer.as_str()), ("ChatGPT-Account-Id", account), ("User-Agent", USER_AGENT)],
    )?;
    if status != 200 {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(&body) else { return Ok(None) };
    // `rate_limit` is null on plans without windows, but always there.
    let Some(main) = v.get("rate_limit") else { return Ok(None) };
    let mut groups = vec![Group { name: None, windows: codex_wins(main, &CODEX_HTTP, false) }];
    for l in v["additional_rate_limits"].as_array().into_iter().flatten() {
        let w = codex_wins(&l["rate_limit"], &CODEX_HTTP, true);
        if !w.is_empty() {
            let name = l["limit_name"].as_str().or_else(|| l["metered_feature"].as_str());
            groups.push(Group { name: name.map(String::from), windows: w });
        }
    }
    Ok(Some(Limits { plan: codex_plan(&v["plan_type"]), groups }))
}

/// Asks a short-lived `codex app-server` for live rate limits over JSON-RPC (stdio).
fn codex_app_server() -> Result<Limits, String> {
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
    let result = codex_rpc(&mut send, &rx, Duration::from_secs(45));
    // The whole tree: started through npm's `codex.cmd`, `child` is only the shim.
    util::kill_tree(&mut child);
    Ok(codex_rpc_limits(&result?))
}

/// The app-server conversation: `initialize`; on its answer `initialized` and
/// `account/rateLimits/read`; the answer to that is the result. Other lines are skipped.
fn codex_rpc(send: &mut impl FnMut(Value), rx: &mpsc::Receiver<String>, timeout: Duration) -> Result<Value, String> {
    send(json!({"id": 1, "method": "initialize",
                "params": {"clientInfo": {"name": "aiusage", "version": env!("CARGO_PKG_VERSION")}}}));
    let deadline = Instant::now() + timeout;
    loop {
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
    }
}

fn codex_rpc_limits(r: &Value) -> Limits {
    let main = &r["rateLimits"];
    let main_id = main["limitId"].as_str().unwrap_or("codex");
    let mut groups = vec![Group { name: None, windows: codex_wins(main, &CODEX_RPC, false) }];
    if let Some(by_id) = r["rateLimitsByLimitId"].as_object() {
        for (k, l) in by_id {
            if k == main_id {
                continue;
            }
            let w = codex_wins(l, &CODEX_RPC, true);
            if !w.is_empty() {
                let name = l["limitName"].as_str().unwrap_or(k).to_string();
                groups.push(Group { name: Some(name), windows: w });
            }
        }
    }
    Limits { plan: codex_plan(&main["planType"]), groups }
}

// ---------------------------------------------------------------- Grok

/// Access token and its expiry (unix s) from Grok's own sign-in file.
fn grok_auth() -> Result<(String, Option<i64>), String> {
    let missing = "Grok sign-in not found. Run `grok login`.";
    let bytes = std::fs::read(util::home().join(".grok").join("auth.json")).map_err(|_| missing)?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    // One entry per sign-in issuer; the limits belong to a grok.com (OIDC) account, an API
    // key has none.
    let entry = v
        .as_object()
        .and_then(|o| o.values().find(|e| e["auth_mode"].as_str() == Some("oidc") && e["key"].is_string()))
        .ok_or(missing)?;
    let token = entry["key"].as_str().unwrap_or_default().to_string();
    Ok((token, entry["expires_at"].as_str().and_then(parse_iso)))
}

/// The billing endpoint behind Grok's own `/usage` panel: one usage pool per period (weekly
/// on SuperGrok), shared between Grok Build and grok.com. `grok usage --json` would be the
/// documented way, but it needs Grok's background service, which Windows doesn't have yet.
fn grok() -> Result<Limits, String> {
    let expired = |exp: Option<i64>| exp.is_some_and(|e| e <= util::now() + 60);
    let (mut token, mut exp) = grok_auth()?;
    if expired(exp) {
        // Tokens last a few hours and only the CLI may renew them: an authenticated call
        // gives it the chance to.
        if let Some(bin) = find_bin("grok") {
            let _ = run(&bin, &["models"], Duration::from_secs(30));
        }
        (token, exp) = grok_auth()?;
        if expired(exp) {
            return Err("Sign-in expired. Open Grok once to refresh it.".into());
        }
    }
    grok_billing(GROK_BILLING_URL, &token)
}

const GROK_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";

fn grok_billing(url: &str, token: &str) -> Result<Limits, String> {
    let bearer = format!("Bearer {token}");
    let (status, body) = http_get(
        url,
        &[("Authorization", bearer.as_str()), ("X-XAI-Token-Auth", "xai-grok-cli"), ("User-Agent", USER_AGENT)],
    )?;
    match status {
        200 => {}
        401 | 403 => return Err("Not authorized. Open Grok once to refresh sign-in.".into()),
        s => return Err(bad_status(s)),
    }
    let v: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    grok_limits(&v["config"])
}

fn grok_limits(c: &Value) -> Result<Limits, String> {
    let period = &c["currentPeriod"];
    // The response is protobuf JSON, which leaves out zero values: right after a reset
    // (nothing used yet) `creditUsagePercent` is simply missing.
    let used = match &c["creditUsagePercent"] {
        Value::Null if period.is_object() => 0.0,
        u => u.as_f64().ok_or("Unexpected Grok billing response")?,
    };
    let start = period["start"].as_str().and_then(parse_iso);
    let end = period["end"].as_str().and_then(parse_iso);
    let secs = match (start, end) {
        (Some(s), Some(e)) if e > s => e - s,
        _ => WEEK,
    };
    let label = match period["type"].as_str() {
        Some(t) if t.ends_with("MONTHLY") => "Monthly".to_string(),
        _ => window_label(secs / 60),
    };
    // The pool is the long window whatever its period: it drives the weekly ring.
    let kind = if secs <= DAY { "5h" } else { "weekly" };
    Ok(Limits {
        plan: None,
        groups: vec![Group { name: None, windows: vec![win(&label, kind, 100.0 - used, end, secs)] }],
    })
}

// ---------------------------------------------------------------- Antigravity

fn agy() -> Result<Limits, String> {
    let bin = find_bin("agy").ok_or("agy not found")?;
    let out = run_env(&bin, &["usage", "--json"], AGY_QUIET, Duration::from_secs(45))?;
    agy_limits(&out)
}

/// `agy usage --json`.
fn agy_limits(out: &str) -> Result<Limits, String> {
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

const NPM_REGISTRY: &str = "https://registry.npmjs.org";

fn npm_dist_tag(pkg: &str, tag: &str) -> Result<String, String> {
    npm_dist_tag_at(NPM_REGISTRY, pkg, tag)
}

fn npm_dist_tag_at(base: &str, pkg: &str, tag: &str) -> Result<String, String> {
    let url = format!("{base}/-/package/{}/dist-tags", pkg.replace('/', "%2f"));
    let (status, body) = http_get(&url, &[])?;
    if status != 200 {
        return Err(format!("npm registry returned HTTP {status}"));
    }
    let v: Value = serde_json::from_str(&body).map_err(|_| "Unexpected npm registry response".to_string())?;
    v[tag].as_str().map(String::from).ok_or_else(|| format!("npm has no \"{tag}\" version of {pkg}"))
}

/// The release server agy's own auto-updater asks (`updater.checkManifest` in agy.exe;
/// undocumented). agy has no command that only checks for an update: `agy update` installs
/// right away, and its `--bg-updater` is switched off for the widget (see [`AGY_QUIET`]).
/// `live_agy_release_server` checks that agy.exe still uses it.
const AGY_UPDATE_BASE: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app";

/// agy builds the manifest URL as `"%s/manifests/%s_%s%s.json"`: base, Go's GOOS and GOARCH,
/// and a suffix that is empty for the stable channel.
fn agy_manifest_url(base: &str, os: &str, arch: &str) -> Option<String> {
    let goos = match os {
        "macos" => "darwin",
        "windows" | "linux" => os,
        _ => return None,
    };
    let goarch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return None,
    };
    Some(format!("{base}/manifests/{goos}_{goarch}.json"))
}

/// The version in a release manifest: `{"version": "1.5.27", "url": …, "sha512": …}`.
fn agy_manifest_version(status: u16, body: &str) -> Result<String, String> {
    if status != 200 {
        return Err(format!("agy release server returned HTTP {status}"));
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["version"].as_str().and_then(util::extract_version))
        .ok_or_else(|| "Unexpected agy release manifest".to_string())
}

/// Newest stable agy, from the server agy's own updater reads.
fn agy_latest() -> Result<String, String> {
    agy_latest_at(AGY_UPDATE_BASE, std::env::consts::OS, std::env::consts::ARCH)
}

fn agy_latest_at(base: &str, os: &str, arch: &str) -> Result<String, String> {
    let url = agy_manifest_url(base, os, arch).ok_or("No agy release manifest for this platform")?;
    let (status, body) = http_get(&url, &[("User-Agent", USER_AGENT)])?;
    agy_manifest_version(status, &body)
}

/// `grok update --check --json`: `{"currentVersion": …, "latestVersion": …}`.
fn grok_version_check(out: &str) -> Result<(Option<String>, String), String> {
    let v: Value = serde_json::from_str(out.trim()).map_err(|_| "Unexpected `grok update --check` output".to_string())?;
    let latest = v["latestVersion"].as_str().ok_or("`grok update --check` gave no latest version")?;
    Ok((v["currentVersion"].as_str().map(String::from), latest.to_string()))
}

/// Claude Code's own update channel ("latest" or "stable").
fn claude_channel() -> String {
    std::fs::read(util::claude_home().join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["autoUpdatesChannel"].as_str().map(String::from))
        .unwrap_or_else(|| "latest".into())
}

pub fn fetch_version(id: &str) -> VersionInfo {
    let Some(bin) = find_bin(id) else { return VersionInfo::default() };
    match id {
        "claude" => VersionInfo::new(
            local_version(&bin, &[]),
            npm_dist_tag("@anthropic-ai/claude-code", &claude_channel()),
        ),
        "codex" => VersionInfo::new(local_version(&bin, &[]), npm_dist_tag("@openai/codex", "latest")),
        "grok" => {
            let check = run(&bin, &["update", "--check", "--json"], Duration::from_secs(60))
                .map_err(|e| format!("`grok update --check` failed: {e}"))
                .and_then(|o| grok_version_check(&o));
            match check {
                Ok((Some(current), latest)) => VersionInfo::new(Some(current), Ok(latest)),
                Ok((None, latest)) => VersionInfo::new(local_version(&bin, &[]), Ok(latest)),
                Err(e) => VersionInfo::new(local_version(&bin, &[]), Err(e)),
            }
        }
        "agy" => VersionInfo::new(local_version(&bin, AGY_QUIET), agy_latest()),
        _ => VersionInfo { current: local_version(&bin, &[]), ..Default::default() },
    }
}

pub fn run_update(id: &str) -> Result<(), String> {
    let bin = find_bin(id).ok_or_else(|| format!("{id} not found"))?;
    run(&bin, &["update"], Duration::from_secs(600)).map(|_| ())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn ids(list: &[Provider]) -> Vec<(&str, bool)> {
        list.iter().map(|p| (p.id.as_str(), p.enabled)).collect()
    }

    #[test]
    fn agents_order_and_selection() {
        let fake = |installed: &[&str]| -> Vec<Provider> {
            ALL.iter()
                .map(|&(id, name)| Provider {
                    id: id.into(),
                    name: name.into(),
                    installed: installed.contains(&id),
                    ..Default::default()
                })
                .collect()
        };
        // Never configured: the installed ones, default order.
        let mut l = fake(&["claude", "agy"]);
        apply_agents(&mut l, None);
        assert_eq!(ids(&l), [("claude", true), ("codex", false), ("grok", false), ("agy", true)]);
        // Picked ones first in the chosen order, installed or not; the rest in default order.
        let pick = vec!["grok".to_string(), "claude".to_string()];
        apply_agents(&mut l, Some(&pick));
        assert_eq!(ids(&l), [("grok", true), ("claude", true), ("codex", false), ("agy", false)]);
        // Back to an empty pick: nothing shown, default order again.
        apply_agents(&mut l, Some(&[]));
        assert_eq!(ids(&l), [("claude", false), ("codex", false), ("grok", false), ("agy", false)]);
    }

    #[test]
    fn agents_sanitized() {
        let s = |v: &[&str]| sanitize_agents(&v.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(s(&["agy", "bogus", "claude", "agy", ""]), ["agy", "claude"]);
        assert!(s(&[]).is_empty());
    }

    #[test]
    fn codex_windows_from_both_sources() {
        let http = json!({
            "primary_window": {"used_percent": 12, "limit_window_seconds": 18000, "reset_at": 1_796_428_739},
            "secondary_window": {"used_percent": 1.5, "limit_window_seconds": 604_800, "reset_at": 1_796_931_893}
        });
        let w = codex_wins(&http, &CODEX_HTTP, false);
        assert_eq!((w[0].kind.as_str(), w[0].label.as_str(), w[0].left, w[0].window_secs), ("5h", "5-hour", 88.0, H5));
        assert_eq!((w[1].kind.as_str(), w[1].label.as_str(), w[1].left), ("weekly", "Weekly", 98.5));
        assert_eq!(w[1].resets_at, Some(1_796_931_893));

        let rpc = json!({"primary": {"usedPercent": 40, "windowDurationMins": 10080, "resetsAt": 5}, "secondary": null});
        let w = codex_wins(&rpc, &CODEX_RPC, true);
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].kind.as_str(), w[0].window_secs, w[0].left), ("weekly-x", WEEK, 60.0));
        assert!(codex_wins(&Value::Null, &CODEX_HTTP, false).is_empty());
    }

    #[test]
    fn grok_pool() {
        let period = json!({"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": "2026-12-07T15:50:08.202400+00:00", "end": "2026-12-14T15:50:08.202400+00:00"});
        let w = &grok_limits(&json!({"currentPeriod": period, "creditUsagePercent": 37.5})).unwrap().groups[0].windows[0];
        assert_eq!((w.kind.as_str(), w.left, w.window_secs), ("weekly", 62.5, WEEK));
        // Right after a reset the zero usage is left out of the response.
        let w = &grok_limits(&json!({"currentPeriod": period, "onDemandCap": {"val": 0}})).unwrap().groups[0].windows[0];
        assert_eq!(w.left, 100.0);
        assert!(grok_limits(&json!({})).is_err());
    }

    #[test]
    fn claude_refresh_saves_like_claude_code() {
        let mut o = json!({"accessToken": "a1", "refreshToken": "r1", "expiresAt": 1, "scopes": ["user:inference"], "subscriptionType": "max"});
        let resp = json!({"access_token": "a2", "refresh_token": "r2", "expires_in": 28_800, "refresh_token_expires_in": 100, "scope": "user:inference user:profile"});
        claude_apply_refresh(&mut o, &resp, 1_000).unwrap();
        assert_eq!(o["accessToken"], "a2");
        assert_eq!(o["refreshToken"], "r2");
        assert_eq!(o["expiresAt"], 1_000 + 28_800_000);
        assert_eq!(o["refreshTokenExpiresAt"], 101_000);
        assert_eq!(o["scopes"], json!(["user:inference", "user:profile"]));
        assert_eq!(o["subscriptionType"], "max", "other fields are kept");
        // No rotation: the old refresh token stays.
        claude_apply_refresh(&mut o, &json!({"access_token": "a3", "expires_in": 10}), 0).unwrap();
        assert_eq!((o["refreshToken"].as_str(), o["scopes"].as_array().map(Vec::len)), (Some("r2"), Some(2)));
        assert!(claude_apply_refresh(&mut o, &json!({"expires_in": 10}), 0).is_err());
    }

    #[test]
    fn claude_lock_is_exclusive_and_released() {
        let dir = std::env::temp_dir().join(format!("aiusage-lock-{}", std::process::id())).join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join(".oauth_refresh.lock");
        let legacy = PathBuf::from(format!("{}.lock", std::fs::canonicalize(&dir).unwrap().display()));
        {
            let _held = ClaudeLock::acquire(&dir).unwrap();
            assert!(lock.is_dir() && legacy.is_dir());
        }
        assert!(!lock.exists() && !legacy.exists(), "released on drop");
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn agy_manifest_url_per_platform() {
        let url = |os, arch| agy_manifest_url("https://srv", os, arch).map(|u| u.trim_start_matches("https://srv").to_string());
        assert_eq!(url("windows", "x86_64").as_deref(), Some("/manifests/windows_amd64.json"));
        assert_eq!(url("windows", "aarch64").as_deref(), Some("/manifests/windows_arm64.json"));
        assert_eq!(url("macos", "aarch64").as_deref(), Some("/manifests/darwin_arm64.json"));
        assert_eq!(url("linux", "x86_64").as_deref(), Some("/manifests/linux_amd64.json"));
        assert_eq!(url("freebsd", "x86_64"), None);
        assert_eq!(url("windows", "x86"), None);
    }

    #[test]
    fn agy_manifest_parsed_or_explained() {
        let ok = r#"{"version": "1.5.27", "url": "https://storage.googleapis.com/x.exe", "sha512": "de9b"}"#;
        assert_eq!(agy_manifest_version(200, ok), Ok("1.5.27".to_string()));
        assert_eq!(agy_manifest_version(200, r#"{"version": "v2.0.1"}"#), Ok("2.0.1".to_string()));
        // A moved server, a changed shape or an HTML error page: an error for the popup,
        // never a bogus version.
        assert_eq!(agy_manifest_version(404, "<!doctype html>"), Err("agy release server returned HTTP 404".into()));
        for body in ["<!doctype html><title>404</title>", r#"{"latest": "1.5.27"}"#, r#"{"version": "stable"}"#, r#"{"version": 2}"#, ""] {
            assert_eq!(agy_manifest_version(200, body), Err("Unexpected agy release manifest".into()), "{body}");
        }
    }

    #[test]
    fn grok_version_check_parsed_or_explained() {
        let out = "{\"currentVersion\": \"0.2.1\", \"latestVersion\": \"0.3.0\"}\n";
        assert_eq!(grok_version_check(out), Ok((Some("0.2.1".into()), "0.3.0".into())));
        assert!(grok_version_check(r#"{"currentVersion": "0.2.1"}"#).is_err());
        assert!(grok_version_check("can't check for updates").is_err());
    }

    #[test]
    fn version_error_kept_apart_from_versions() {
        let v = VersionInfo::new(Some("1.5.26".into()), Ok("1.5.27".into()));
        assert!(v.update_available() && v.error.is_none());
        let v = VersionInfo::new(Some("1.5.27".into()), Ok("1.5.27".into()));
        assert!(!v.update_available());
        let v = VersionInfo::new(Some("1.5.27".into()), Err("agy release server returned HTTP 404".into()));
        assert!(!v.update_available() && v.latest.is_none());
        assert_eq!(v.error.as_deref(), Some("agy release server returned HTTP 404"));
    }

    /// A one-shot HTTP server on localhost: answers one request with `status` and `body`,
    /// and its thread returns the request it got (head and body).
    pub(crate) fn serve_once(status: &'static str, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            let mut read = |req: &mut Vec<u8>| {
                let n = conn.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
                n
            };
            let head_end = loop {
                if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                if read(&mut req) == 0 {
                    break req.len();
                }
            };
            let head = String::from_utf8_lossy(&req[..head_end]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            while req.len() < head_end + len && read(&mut req) > 0 {}
            let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            conn.write_all(head.as_bytes()).unwrap();
            conn.write_all(body.as_bytes()).unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        (base, server)
    }

    /// The request's header `name` (case-insensitive), if any.
    fn header<'a>(req: &'a str, name: &str) -> Option<&'a str> {
        req.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    /// The request's body.
    fn body(req: &str) -> &str {
        req.split_once("\r\n\r\n").map_or("", |(_, b)| b)
    }

    /// A scratch directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("aiusage-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            TempDir(d)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn kinds(ws: &[Win]) -> Vec<(&str, f64)> {
        ws.iter().map(|w| (w.kind.as_str(), w.left)).collect()
    }

    // ------------------------------------------------ Claude: GET /api/oauth/usage

    #[test]
    fn claude_usage_endpoint() {
        let resp = r#"{"limits": [
            {"kind": "session", "percent": 30, "resets_at": "2026-12-09T20:00:00Z"},
            {"kind": "weekly_scoped", "group": "weekly", "percent": 40, "scope": {"model": {"display_name": "Fable"}}},
            {"kind": "weekly_all", "percent_precise": 12.5}
        ]}"#;
        let (base, server) = serve_once("200 OK", resp);
        let w = claude_usage(&format!("{base}/api/oauth/usage"), "tok").unwrap();
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /api/oauth/usage HTTP/1.1\r\n"), "{req}");
        assert_eq!(header(&req, "authorization"), Some("Bearer tok"));
        assert_eq!(header(&req, "anthropic-beta"), Some("oauth-2025-04-20"));
        assert_eq!(kinds(&w), [("5h", 70.0), ("weekly", 87.5), ("weekly-x", 60.0)]);
        assert_eq!(w[2].label, "Fable weekly");
        assert_eq!(w[0].resets_at, parse_iso("2026-12-09T20:00:00Z"));
    }

    #[test]
    fn claude_usage_endpoint_legacy_shape_and_errors() {
        let legacy = r#"{"five_hour": {"utilization": 10}, "seven_day": {"utilization": 20}, "seven_day_opus": {"utilization": 5}}"#;
        let (base, server) = serve_once("200 OK", legacy);
        let w = claude_usage(&base, "tok").unwrap();
        server.join().unwrap();
        assert_eq!(kinds(&w), [("5h", 90.0), ("weekly", 80.0), ("weekly-x", 95.0)]);

        for (status, want) in [
            ("401 Unauthorized", "Not authorized. Open Claude Code once to refresh sign-in."),
            ("429 Too Many Requests", "Usage API rate-limited; will retry."),
            ("500 Internal Server Error", "Usage API returned HTTP 500"),
            // A reshaped response must not pass for a good fetch with no windows.
            ("200 OK", "Unexpected Claude usage response"),
        ] {
            let (base, server) = serve_once(status, r#"{"usage": {"session": 30}}"#);
            let r = claude_usage(&base, "tok");
            server.join().unwrap();
            assert_eq!(r.err().as_deref(), Some(want), "{status}");
        }
    }

    // ------------------------------------------------ Claude: POST /v1/oauth/token

    fn claude_creds_file(dir: &Path, access: &str, refresh: &str) -> PathBuf {
        let path = dir.join(".credentials.json");
        let creds = json!({"claudeAiOauth": {
            "accessToken": access, "refreshToken": refresh, "expiresAt": 1,
            "scopes": ["user:inference", "user:profile"], "subscriptionType": "max"
        }});
        std::fs::write(&path, creds.to_string()).unwrap();
        path
    }

    #[test]
    fn claude_token_endpoint_renews_and_saves() {
        let dir = TempDir::new("claude-refresh");
        let path = claude_creds_file(&dir.0, "old", "r1");
        let (base, server) = serve_once("200 OK", r#"{"access_token": "new", "refresh_token": "r2", "expires_in": 28800}"#);
        let fresh = claude_refresh(&path, "old", &format!("{base}/v1/oauth/token")).unwrap();
        let req = server.join().unwrap();

        assert!(req.starts_with("POST /v1/oauth/token HTTP/1.1\r\n"), "{req}");
        assert_eq!(header(&req, "content-type"), Some("application/json"));
        let sent: Value = serde_json::from_str(body(&req)).unwrap();
        assert_eq!(sent["grant_type"], "refresh_token");
        assert_eq!(sent["refresh_token"], "r1");
        assert_eq!(sent["client_id"], CLAUDE_CLIENT_ID);
        assert_eq!(sent["scope"], "user:inference user:profile");

        let saved = read_json(&path).unwrap();
        assert_eq!(saved, fresh);
        assert_eq!(saved["claudeAiOauth"]["accessToken"], "new");
        assert_eq!(saved["claudeAiOauth"]["refreshToken"], "r2");
        assert_eq!(saved["claudeAiOauth"]["subscriptionType"], "max");
        assert!(!dir.0.join(".oauth_refresh.lock").exists(), "lock released");
    }

    #[test]
    fn claude_token_endpoint_rules() {
        let dir = TempDir::new("claude-refresh-rules");
        // Renewed by someone else in the meantime: no request (nothing listens on port 9).
        let path = claude_creds_file(&dir.0, "renewed", "r1");
        let got = claude_refresh(&path, "old", "http://127.0.0.1:9/v1/oauth/token").unwrap();
        assert_eq!(got["claudeAiOauth"]["accessToken"], "renewed");

        // Refused refresh token: signed out, and the file is left alone.
        let path = claude_creds_file(&dir.0, "old", "r1");
        let before = std::fs::read(&path).unwrap();
        let (base, server) = serve_once("400 Bad Request", r#"{"error": "invalid_grant"}"#);
        let r = claude_refresh(&path, "old", &base);
        server.join().unwrap();
        assert_eq!(r.err().as_deref(), Some(CLAUDE_SIGNED_OUT));
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // Server trouble: retried later, file left alone.
        let (base, server) = serve_once("503 Service Unavailable", "");
        let r = claude_refresh(&path, "old", &base);
        server.join().unwrap();
        assert!(r.unwrap_err().contains("HTTP 503"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    // ------------------------------------------------ Codex: GET /backend-api/wham/usage

    #[test]
    fn codex_usage_endpoint() {
        let dir = TempDir::new("codex-http");
        let auth = dir.0.join("auth.json");
        std::fs::write(&auth, r#"{"tokens": {"access_token": "tok", "account_id": "acc"}}"#).unwrap();
        let resp = r#"{"plan_type": "pro",
            "rate_limit": {"primary_window": {"used_percent": 25, "limit_window_seconds": 18000, "reset_at": 100},
                           "secondary_window": {"used_percent": 10, "limit_window_seconds": 604800, "reset_at": 200}},
            "additional_rate_limits": [{"limit_name": "GPT-5.5-Codex-Spark",
                "rate_limit": {"primary_window": {"used_percent": 50, "limit_window_seconds": 18000}}}]}"#;
        let (base, server) = serve_once("200 OK", resp);
        let l = codex_http_at(&format!("{base}/backend-api/wham/usage"), &auth).unwrap().unwrap();
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /backend-api/wham/usage HTTP/1.1\r\n"), "{req}");
        assert_eq!(header(&req, "authorization"), Some("Bearer tok"));
        assert_eq!(header(&req, "chatgpt-account-id"), Some("acc"));
        assert_eq!(l.plan.as_deref(), Some("Pro"));
        assert_eq!(kinds(&l.groups[0].windows), [("5h", 75.0), ("weekly", 90.0)]);
        assert_eq!(l.groups[1].name.as_deref(), Some("GPT-5.5-Codex-Spark"));
        assert_eq!(kinds(&l.groups[1].windows), [("5h-x", 50.0)]);
    }

    #[test]
    fn codex_usage_endpoint_falls_back_to_app_server() {
        let dir = TempDir::new("codex-http-fallback");
        let auth = dir.0.join("auth.json");
        // No sign-in file, or an API-key sign-in: not answerable over HTTP, no request.
        assert!(codex_http_at("http://127.0.0.1:9", &auth).unwrap().is_none());
        std::fs::write(&auth, r#"{"OPENAI_API_KEY": "sk-x", "tokens": null}"#).unwrap();
        assert!(codex_http_at("http://127.0.0.1:9", &auth).unwrap().is_none());
        // Rejected token or an unknown shape: the app-server takes over.
        std::fs::write(&auth, r#"{"tokens": {"access_token": "tok", "account_id": "acc"}}"#).unwrap();
        for (status, resp) in [("401 Unauthorized", "{}"), ("200 OK", r#"{"something_else": 1}"#), ("200 OK", "<html>")] {
            let (base, server) = serve_once(status, resp);
            let r = codex_http_at(&base, &auth);
            server.join().unwrap();
            assert!(r.unwrap().is_none(), "{status} {resp}");
        }
    }

    // ------------------------------------------------ Codex: `codex app-server` (JSON-RPC)

    /// Plays `codex app-server`: `replies[i]` are the lines it prints after the i-th message
    /// it gets. Returns the methods it was sent.
    fn fake_app_server(replies: Vec<Vec<String>>, timeout: Duration) -> (Result<Value, String>, Vec<String>) {
        let (to_server, from_client) = mpsc::channel::<Value>();
        let (to_client, rx) = mpsc::channel::<String>();
        let server = std::thread::spawn(move || {
            let mut methods = Vec::new();
            let mut replies = replies.into_iter();
            while let Ok(m) = from_client.recv() {
                methods.push(m["method"].as_str().unwrap_or("").to_string());
                for line in replies.next().unwrap_or_default() {
                    let _ = to_client.send(line);
                }
            }
            methods
        });
        let mut send = |v: Value| to_server.send(v).unwrap();
        let r = codex_rpc(&mut send, &rx, timeout);
        drop(to_server); // ends the fake server's loop
        (r, server.join().unwrap())
    }

    #[test]
    fn codex_app_server_protocol() {
        let limits = json!({
            "rateLimits": {"limitId": "codex", "planType": "plus",
                "primary": {"usedPercent": 25, "windowDurationMins": 300, "resetsAt": 1},
                "secondary": {"usedPercent": 10, "windowDurationMins": 10080, "resetsAt": 2}},
            "rateLimitsByLimitId": {
                "codex": {"primary": {"usedPercent": 25, "windowDurationMins": 300}},
                "spark": {"limitName": "Spark", "primary": {"usedPercent": 50, "windowDurationMins": 300}}}
        });
        let replies = vec![
            // initialize: log noise and a notification before the answer
            vec!["WARN starting up".into(), json!({"method": "account/updated"}).to_string(), json!({"id": 1, "result": {}}).to_string()],
            vec![], // initialized
            vec![json!({"id": 2, "result": limits}).to_string()],
        ];
        let (r, methods) = fake_app_server(replies, Duration::from_secs(5));
        assert_eq!(methods, ["initialize", "initialized", "account/rateLimits/read"]);
        let l = codex_rpc_limits(&r.unwrap());
        assert_eq!(l.plan.as_deref(), Some("Plus"));
        assert_eq!(kinds(&l.groups[0].windows), [("5h", 75.0), ("weekly", 90.0)]);
        assert_eq!(l.groups.len(), 2, "the main limit isn't repeated");
        assert_eq!(l.groups[1].name.as_deref(), Some("Spark"));
        assert_eq!(kinds(&l.groups[1].windows), [("5h-x", 50.0)]);
    }

    #[test]
    fn codex_app_server_errors() {
        let replies = vec![
            vec![json!({"id": 1, "result": {}}).to_string()],
            vec![],
            vec![json!({"id": 2, "error": {"code": -32600, "message": "not logged in"}}).to_string()],
        ];
        let (r, _) = fake_app_server(replies, Duration::from_secs(5));
        assert_eq!(r.err().as_deref(), Some("not logged in"));
        // Never answers.
        let (r, methods) = fake_app_server(vec![], Duration::from_millis(200));
        assert_eq!(r.err().as_deref(), Some("codex app-server did not answer"));
        assert_eq!(methods, ["initialize"]);
    }

    // ------------------------------------------------ Grok: GET /v1/billing

    #[test]
    fn grok_billing_endpoint() {
        let resp = r#"{"config": {"currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY",
            "start": "2026-12-07T15:50:08Z", "end": "2026-12-14T15:50:08Z"}, "creditUsagePercent": 20}}"#;
        let (base, server) = serve_once("200 OK", resp);
        let l = grok_billing(&format!("{base}/v1/billing?format=credits"), "tok").unwrap();
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /v1/billing?format=credits HTTP/1.1\r\n"), "{req}");
        assert_eq!(header(&req, "authorization"), Some("Bearer tok"));
        assert_eq!(header(&req, "x-xai-token-auth"), Some("xai-grok-cli"));
        assert_eq!(kinds(&l.groups[0].windows), [("weekly", 80.0)]);
        assert_eq!(l.groups[0].windows[0].resets_at, parse_iso("2026-12-14T15:50:08Z"));

        for (status, resp, want) in [
            ("401 Unauthorized", "{}", "Not authorized. Open Grok once to refresh sign-in."),
            ("429 Too Many Requests", "{}", "Usage API rate-limited; will retry."),
            ("200 OK", r#"{"config": {}}"#, "Unexpected Grok billing response"),
        ] {
            let (base, server) = serve_once(status, resp);
            let r = grok_billing(&base, "tok");
            server.join().unwrap();
            assert_eq!(r.err().as_deref(), Some(want), "{status}");
        }
    }

    // ------------------------------------------------ npm: GET /-/package/<pkg>/dist-tags

    #[test]
    fn npm_dist_tags_endpoint() {
        let (base, server) = serve_once("200 OK", r#"{"latest": "2.1.340", "stable": "2.1.330"}"#);
        let v = npm_dist_tag_at(&base, "@anthropic-ai/claude-code", "stable");
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /-/package/@anthropic-ai%2fclaude-code/dist-tags HTTP/1.1\r\n"), "{req}");
        assert_eq!(v, Ok("2.1.330".to_string()));

        let (base, server) = serve_once("200 OK", r#"{"latest": "0.175.0"}"#);
        let v = npm_dist_tag_at(&base, "@openai/codex", "stable");
        server.join().unwrap();
        assert_eq!(v.err().as_deref(), Some("npm has no \"stable\" version of @openai/codex"));

        let (base, server) = serve_once("404 Not Found", r#"{"error": "Not found"}"#);
        let v = npm_dist_tag_at(&base, "@openai/codex", "latest");
        server.join().unwrap();
        assert_eq!(v.err().as_deref(), Some("npm registry returned HTTP 404"));
    }

    // ------------------------------------------------ agy: `agy usage --json`

    /// Recorded from agy 1.5.27.
    const AGY_USAGE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"…","command":{"name":"usage","data":{"description":"…","groups":[
        {"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon","buckets":[
            {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.6661454439163208,"reset_time":"2026-12-12T22:01:28Z"},
            {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]},
        {"name":"Claude and GPT models","buckets":[
            {"id":"3p-weekly","window":"weekly","remaining_fraction":1},
            {"id":"3p-5h","window":"5h","remaining_fraction":1}]}]}}}"#;

    #[test]
    fn agy_usage_output() {
        let l = agy_limits(AGY_USAGE).unwrap();
        assert_eq!(l.groups.len(), 1, "only the Gemini group is kept");
        assert_eq!(l.groups[0].name.as_deref(), Some("Gemini Models"));
        let w = &l.groups[0].windows;
        assert_eq!(w.iter().map(|w| (w.kind.as_str(), w.left.round())).collect::<Vec<_>>(), [("5h", 100.0), ("weekly", 67.0)]);
        assert_eq!(w[0].resets_at, None, "an unused bucket's epoch reset is dropped");
        assert_eq!(w[1].resets_at, parse_iso("2026-12-12T22:01:28Z"));

        // No Gemini group (renamed?): everything is shown rather than nothing.
        let other = AGY_USAGE.replace("Gemini Models", "Google Models");
        assert_eq!(agy_limits(&other).unwrap().groups.len(), 2);
    }

    #[test]
    fn agy_usage_output_errors() {
        let failed = r#"{"status": "NOT_LOGGED_IN", "command": {}}"#;
        assert_eq!(agy_limits(failed).err().as_deref(), Some("agy usage: NOT_LOGGED_IN"));
        assert_eq!(agy_limits(r#"{"status": "SUCCESS", "command": {"data": {}}}"#).err().as_deref(), Some("agy usage returned no limit groups"));
        assert_eq!(agy_limits("Error: not logged in").err().as_deref(), Some("Unexpected `agy usage` output"));
    }

    /// The whole agy check over real HTTP: URL, headers, response, update decision.
    #[test]
    fn agy_latest_over_http() {
        let (base, server) = serve_once("200 OK", r#"{"version": "1.5.28", "url": "https://x/agy.exe", "sha512": "ab"}"#);
        let latest = agy_latest_at(&base, "windows", "x86_64");
        let req = server.join().unwrap();
        assert_eq!(latest, Ok("1.5.28".to_string()));
        assert!(req.starts_with("GET /manifests/windows_amd64.json HTTP/1.1\r\n"), "{req}");
        assert!(req.to_lowercase().contains(&format!("user-agent: {}", USER_AGENT.to_lowercase())), "{req}");
        let v = VersionInfo::new(Some("1.5.27".into()), latest);
        assert!(v.update_available() && v.error.is_none());
    }

    /// A server that moved or changed: an explained error, never a made-up version.
    #[test]
    fn agy_latest_over_http_reports_server_changes() {
        for (status, body, want) in [
            ("404 Not Found", "<!doctype html><title>404 Not Found</title>", "agy release server returned HTTP 404"),
            ("500 Internal Server Error", "", "agy release server returned HTTP 500"),
            ("200 OK", "<!doctype html><p>moved</p>", "Unexpected agy release manifest"),
            ("200 OK", r#"{"latest_version": "1.5.28"}"#, "Unexpected agy release manifest"),
        ] {
            let (base, server) = serve_once(status, body);
            let v = VersionInfo::new(Some("1.5.27".into()), agy_latest_at(&base, "windows", "x86_64"));
            server.join().unwrap();
            assert_eq!(v.error.as_deref(), Some(want), "{status} {body}");
            assert!(v.latest.is_none() && !v.update_available());
        }
        // No manifest for the platform: no request at all.
        assert!(agy_latest_at("http://127.0.0.1:9", "freebsd", "x86_64").is_err());
    }

    /// app.js reads `versionError` from the snapshot.
    #[test]
    fn version_error_reaches_the_page() {
        let p = Provider { version_error: Some("agy release server returned HTTP 404".into()), ..Default::default() };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["versionError"], "agy release server returned HTTP 404");
        assert_eq!(serde_json::to_value(Provider::default()).unwrap()["versionError"], Value::Null);
    }

    /// The agy update check copies what agy.exe does internally, so it breaks silently if a
    /// new agy moves to another server: this checks the installed agy.exe still names the same
    /// server and URL template, and that the server answers. Runs with the other live tests.
    #[test]
    #[ignore]
    fn live_agy_release_server() {
        let Some(bin) = find_bin("agy") else {
            println!("agy not installed; skipped");
            return;
        };
        let exe = std::fs::read(&bin).unwrap();
        let has = |s: &str| exe.windows(s.len()).any(|w| w == s.as_bytes());
        assert!(has(AGY_UPDATE_BASE), "{} no longer names {AGY_UPDATE_BASE}", bin.display());
        assert!(has("%s/manifests/%s_%s%s.json"), "agy's manifest URL template changed");
        let latest = agy_latest().expect("agy release server");
        let current = local_version(&bin, AGY_QUIET);
        println!("agy: installed {current:?}, newest {latest}");
        assert!(current.is_none_or(|c| !util::is_newer(&c, &latest)), "installed agy is newer than the server's");
    }


    // ------------------------------------------------ live: the real endpoints and CLIs
    //
    // `cargo test --release live -- --ignored --nocapture` calls everything above for real,
    // with this machine's sign-ins and installed CLIs, and fails on whatever no longer works.
    // Most sources are undocumented, so run it after a CLI update. Not called for real:
    // `<cli> update` (it installs) and Claude's token renewal (it rotates the real refresh
    // token; the offline tests above cover it).

    /// Every CLI subcommand the widget runs, per provider.
    const CLI_SUBCOMMANDS: [(&str, &[&str]); 4] = [
        ("claude", &["update"]),
        ("codex", &["update", "app-server"]),
        ("grok", &["update", "models"]),
        ("agy", &["update", "usage"]),
    ];

    fn report(failures: Vec<String>) {
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    /// Claude, Codex (HTTP), Grok (HTTP, `grok models` if its token expired), `agy usage --json`.
    #[test]
    #[ignore]
    fn live_limits() {
        let mut failures = Vec::new();
        for p in initial().iter().filter(|p| p.installed) {
            let t = Instant::now();
            match fetch_limits(&p.id) {
                Ok(l) => {
                    println!("{} ({:?}) in {:.1?}", p.id, l.plan, t.elapsed());
                    for w in l.groups.iter().flat_map(|g| g.windows.iter().map(move |w| (&g.name, w))) {
                        println!("  {:?} {} [{}] {:.1}% left, resets {:?}", w.0, w.1.label, w.1.kind, w.1.left, w.1.resets_at);
                    }
                    let rings = l.groups.iter().flat_map(|g| &g.windows).any(|w| w.kind == "5h" || w.kind == "weekly");
                    if !rings {
                        failures.push(format!("{}: no 5-hour or weekly window", p.id));
                    }
                }
                Err(e) => failures.push(format!("{}: {e}", p.id)),
            }
        }
        report(failures);
    }

    /// The fallback that `codex_http` rarely needs, run on purpose.
    #[test]
    #[ignore]
    fn live_codex_app_server() {
        if find_bin("codex").is_none() {
            return println!("codex not installed; skipped");
        }
        let l = codex_app_server().expect("codex app-server");
        println!("codex app-server: {:?} {:?}", l.plan, kinds(&l.groups[0].windows));
        assert!(!l.groups[0].windows.is_empty());
    }

    /// `<cli> --version`, npm dist-tags, `grok update --check --json` and agy's release server.
    #[test]
    #[ignore]
    fn live_versions() {
        let mut failures = Vec::new();
        for p in initial().iter().filter(|p| p.installed) {
            let v = fetch_version(&p.id);
            println!("{}: installed {:?}, newest {:?}, error {:?}", p.id, v.current, v.latest, v.error);
            if v.current.is_none() {
                failures.push(format!("{}: `--version` gave no version", p.id));
            }
            if let Some(e) = v.error {
                failures.push(format!("{}: {e}", p.id));
            }
        }
        report(failures);
    }

    /// The subcommands the widget runs still exist (`--help` only, nothing is updated).
    #[test]
    #[ignore]
    fn live_cli_subcommands() {
        let mut failures = Vec::new();
        for (id, subs) in CLI_SUBCOMMANDS {
            let Some(bin) = find_bin(id) else {
                println!("{id} not installed; skipped");
                continue;
            };
            let envs: &[(&str, &str)] = if id == "agy" { AGY_QUIET } else { &[] };
            // agy (Go) prints its help to stderr.
            let out = util::command(&bin).arg("--help").envs(envs.iter().copied()).output().unwrap();
            let help = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            for sub in subs {
                let listed = help
                    .lines()
                    .any(|l| l.trim_start().split(|c: char| c.is_whitespace() || c == '|').next() == Some(*sub));
                println!("{id} {sub}: {}", if listed { "listed" } else { "MISSING" });
                if !listed {
                    failures.push(format!("{id}: `--help` no longer lists `{sub}`"));
                }
            }
        }
        report(failures);
    }
}
