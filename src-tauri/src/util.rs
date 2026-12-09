use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default()
}

/// Codex's data directory (`CODEX_HOME`, else `~/.codex`).
pub fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".codex"))
}

/// Finds a CLI (cached). A cached path is re-resolved only once it stops existing, so an
/// uninstall/reinstall elsewhere is still picked up.
pub fn find_bin(name: &str) -> Option<PathBuf> {
    static CACHE: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(p) = cache.lock().unwrap().get(name) {
        if p.is_file() {
            return Some(p.clone());
        }
    }
    let found = search_bin(name);
    let mut c = cache.lock().unwrap();
    match &found {
        Some(p) => c.insert(name.to_string(), p.clone()),
        None => c.remove(name),
    };
    found
}

/// Searches PATH, falling back to the default install locations of each harness
/// (GUI apps on macOS/Linux often start with a minimal PATH).
fn search_bin(name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ""] } else { &[""] };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let h = home();
    dirs.push(h.join(".local").join("bin"));
    dirs.push(h.join(".grok").join("bin"));
    if cfg!(windows) {
        if let Some(la) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            dirs.push(la.join("agy").join("bin"));
            dirs.push(la.join("Programs").join("OpenAI").join("Codex").join("bin"));
        }
        if let Some(ad) = std::env::var_os("APPDATA").map(PathBuf::from) {
            dirs.push(ad.join("npm"));
        }
    } else {
        dirs.push(h.join(".npm-global").join("bin"));
        dirs.push("/opt/homebrew/bin".into());
        dirs.push("/usr/local/bin".into());
        dirs.push("/usr/bin".into());
    }
    for d in dirs {
        for e in exts {
            let p = d.join(format!("{name}{e}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// A command that never opens a console window and has stdin closed.
pub fn command(bin: &Path) -> Command {
    let mut c = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

/// Runs a command with a timeout. Ok(stdout) on success, Err(short reason) otherwise.
pub fn run(bin: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    run_env(bin, args, &[], timeout)
}

/// [`run`] with extra environment variables for the child.
pub fn run_env(bin: &Path, args: &[&str], envs: &[(&str, &str)], timeout: Duration) -> Result<String, String> {
    let mut child = command(bin)
        .args(args)
        .envs(envs.iter().copied())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let t_out = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err("timed out".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    if status.success() {
        Ok(stdout)
    } else {
        let last = |s: &str| s.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string());
        Err(last(&stderr)
            .or_else(|| last(&stdout))
            .unwrap_or_else(|| format!("exit code {}", status.code().unwrap_or(-1))))
    }
}

/// Waits (s) before retrying a request that couldn't connect. After a wake from sleep or
/// modern standby the first cycle runs at once, but Wi-Fi needs ~10–20 s to come back:
/// riding that out beats showing "No such host is known" until the next cycle.
const OFFLINE_RETRIES: [u64; 3] = [5, 10, 10];

pub fn http_get(url: &str, headers: &[(&str, &str)]) -> Result<(u16, String), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build()
        .into();
    let host = url.split('/').nth(2).unwrap_or(url);
    let mut waits = OFFLINE_RETRIES.iter();
    let mut resp = loop {
        let mut req = agent.get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        match req.call() {
            Ok(r) => break r,
            // DNS failures arrive as `Io` ("No such host is known", os error 11001).
            Err(ureq::Error::Io(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed) => {
                match waits.next() {
                    Some(&s) => std::thread::sleep(Duration::from_secs(s)),
                    None => return Err(format!("No connection to {host}; will retry.")),
                }
            }
            Err(ureq::Error::Timeout(_)) => return Err(format!("{host} didn't answer in time; will retry.")),
            Err(e) => return Err(e.to_string()),
        }
    };
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    Ok((status, body))
}

/// Waits (as [`http_get`] does after a wake) until `host` resolves, i.e. the network is back.
/// For requests that must not be retried blindly ([`http_post`]).
pub fn wait_online(host: &str) -> Result<(), String> {
    use std::net::ToSocketAddrs;
    let mut waits = OFFLINE_RETRIES.iter();
    loop {
        if (host, 443).to_socket_addrs().is_ok_and(|mut a| a.next().is_some()) {
            return Ok(());
        }
        match waits.next() {
            Some(&s) => std::thread::sleep(Duration::from_secs(s)),
            None => return Err(format!("No connection to {host}; will retry.")),
        }
    }
}

/// POSTs a JSON body once: no retries, since a request that reached the server may have
/// changed something there (see [`wait_online`]).
pub fn http_post(url: &str, json: &str, headers: &[(&str, &str)]) -> Result<(u16, String), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build()
        .into();
    let host = url.split('/').nth(2).unwrap_or(url);
    let mut req = agent.post(url).header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = match req.send(json) {
        Ok(r) => r,
        Err(ureq::Error::HostNotFound | ureq::Error::ConnectionFailed) => {
            return Err(format!("No connection to {host}; will retry."))
        }
        Err(ureq::Error::Timeout(_)) => return Err(format!("{host} didn't answer in time; will retry.")),
        Err(e) => return Err(e.to_string()),
    };
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    Ok((status, body))
}

/// Newest file mtime (ms since epoch) among `paths`: a file counts itself, a directory is
/// searched at most `depth` levels down.
pub fn newest_mtime(paths: &[PathBuf], depth: u32) -> Option<u64> {
    fn mtime(md: &std::fs::Metadata) -> Option<u64> {
        let t = md.modified().ok()?;
        Some(t.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0))
    }
    fn walk(dir: &Path, depth: u32, best: &mut Option<u64>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            // On Windows the directory listing already carries type and mtime: no extra syscalls.
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                if depth > 1 {
                    walk(&e.path(), depth - 1, best);
                }
            } else {
                *best = (*best).max(mtime(&md));
            }
        }
    }
    let mut best = None;
    for p in paths {
        match std::fs::metadata(p) {
            Ok(md) if md.is_dir() => walk(p, depth, &mut best),
            Ok(md) => best = best.max(mtime(&md)),
            Err(_) => {}
        }
    }
    best
}

/// Seconds since the last keyboard/mouse input in this session (also grows while locked).
#[cfg(windows)]
pub fn idle_secs() -> u64 {
    #[repr(C)]
    struct LastInputInfo {
        size: u32,
        time: u32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetLastInputInfo(plii: *mut LastInputInfo) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount() -> u32;
    }
    let mut li = LastInputInfo { size: std::mem::size_of::<LastInputInfo>() as u32, time: 0 };
    if unsafe { GetLastInputInfo(&mut li) } == 0 {
        return 0;
    }
    (unsafe { GetTickCount() }.wrapping_sub(li.time) / 1000) as u64
}

#[cfg(not(windows))]
pub fn idle_secs() -> u64 {
    0
}

/// Parses `YYYY-MM-DDTHH:MM:SS[.frac][Z|±HH:MM]` into unix seconds.
pub fn parse_iso(s: &str) -> Option<i64> {
    let num = |a: usize, l: usize| s.get(a..a + l)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (h, mi, se) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let mut rest = s.get(19..)?;
    if rest.starts_with('.') {
        rest = rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    }
    let off = match rest.chars().next() {
        Some(c @ ('+' | '-')) => {
            let hh: i64 = rest.get(1..3)?.parse().ok()?;
            // Minutes follow with or without a colon (+02:00 / +0200), or not at all.
            let mm = rest.get(3..).unwrap_or("").trim_start_matches(':');
            let mm: i64 = mm.get(..2).and_then(|x| x.parse().ok()).unwrap_or(0);
            let v = hh * 3600 + mm * 60;
            if c == '-' {
                -v
            } else {
                v
            }
        }
        _ => 0,
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se - off)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// First `x.y.z`-looking token in a `--version` output.
pub fn extract_version(s: &str) -> Option<String> {
    s.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ','))
        .map(|t| t.trim_start_matches('v'))
        .find(|t| {
            let p: Vec<&str> = t.split('.').collect();
            p.len() >= 3
                && p[..2].iter().all(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit()))
        })
        .map(String::from)
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.split(['.', '-', '+'])
            .take(3)
            .map(|x| x.parse().unwrap_or(0))
            .collect()
    };
    parse(latest) > parse(current)
}

pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso() {
        assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso("2026-12-08T19:02:38Z"), Some(1_796_756_558));
        assert_eq!(parse_iso("2026-12-08T21:02:38.123+02:00"), Some(1_796_756_558));
        assert_eq!(parse_iso("2026-12-08T21:02:38+0200"), Some(1_796_756_558));
        assert_eq!(parse_iso("2026-12-08T13:32:38.5-05:30"), Some(1_796_756_558));
    }

    #[test]
    fn newest_mtime_respects_depth() {
        let root = std::env::temp_dir().join(format!("aiusage-mtime-{}", std::process::id()));
        let deep = root.join("a").join("b");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(root.join("a").join("x"), "1").unwrap();
        std::fs::write(deep.join("y"), "2").unwrap();
        let shallow = newest_mtime(std::slice::from_ref(&root), 1);
        let two = newest_mtime(std::slice::from_ref(&root), 2);
        let three = newest_mtime(std::slice::from_ref(&root), 3);
        let missing = newest_mtime(&[root.join("nope")], 3);
        let file = newest_mtime(&[root.join("a").join("x")], 0);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(file.is_some(), "a file path counts itself");
        assert_eq!(shallow, None, "files only live below depth 1");
        assert!(two.is_some() && three >= two);
        assert_eq!(missing, None);
    }

    #[test]
    fn versions() {
        assert_eq!(extract_version("2.1.334 (Claude Code)").as_deref(), Some("2.1.334"));
        assert_eq!(extract_version("codex-cli 0.173.0").as_deref(), Some("0.173.0"));
        assert_eq!(extract_version("grok 1.0.98 (11c359439e88)").as_deref(), Some("1.0.98"));
        assert_eq!(extract_version("grok 1.0.106 (f5c6f2a85b5a) [stable]").as_deref(), Some("1.0.106"));
        assert_eq!(extract_version("1.5.27\n").as_deref(), Some("1.5.27"), "agy");
        assert_eq!(extract_version("Usage of agy.exe:"), None);
        assert!(is_newer("2.1.340", "2.1.334"));
        assert!(!is_newer("2.1.334", "2.1.334"));
        assert!(is_newer("0.180.0", "0.173.0"));
    }
}
