use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

/// Finds a CLI on PATH, falling back to the default install locations of each harness
/// (GUI apps on macOS/Linux often start with a minimal PATH).
pub fn find_bin(name: &str) -> Option<PathBuf> {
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
    let mut child = command(bin).args(args).spawn().map_err(|e| e.to_string())?;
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

pub fn http_get(url: &str, headers: &[(&str, &str)]) -> Result<(u16, String), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.call().map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    Ok((status, body))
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
            let mm: i64 = rest.get(4..6).and_then(|x| x.parse().ok()).unwrap_or(0);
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
    }

    #[test]
    fn versions() {
        assert_eq!(extract_version("2.1.334 (Claude Code)").as_deref(), Some("2.1.334"));
        assert_eq!(extract_version("codex-cli 0.173.0").as_deref(), Some("0.173.0"));
        assert_eq!(extract_version("grok 1.0.98 (11c359439e88)").as_deref(), Some("1.0.98"));
        assert!(is_newer("2.1.340", "2.1.334"));
        assert!(!is_newer("2.1.334", "2.1.334"));
        assert!(is_newer("0.180.0", "0.173.0"));
    }
}
