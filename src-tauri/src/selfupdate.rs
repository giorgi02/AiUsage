//! The widget's own updates, from its GitHub releases.
//!
//! Every release carries `latest.json` (written by `.github/workflows/release.yml`, in the
//! format of Tauri's updater): the version, and per platform the installer's URL and its
//! minisign signature. A newer version is downloaded, checked against [`PUBKEY`] and
//! installed: on Windows by running the NSIS installer silently, which starts the widget
//! again; on Linux by putting the new AppImage in place of the running one and starting it.
//! A `.deb` install belongs to the package manager and only reports a new version.
//!
//! Done by hand instead of with `tauri-plugin-updater`, which would bring in a second HTTP
//! stack (reqwest) next to the one in `net.rs`.

use crate::util;
use minisign_verify::{PublicKey, Signature};
use serde_json::Value;
use std::time::Duration;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const MANIFEST: &str = "https://github.com/giorgi02/AiUsage/releases/latest/download/latest.json";

/// The public half of the key the release workflow signs installers with (its
/// `TAURI_SIGNING_PRIVATE_KEY` secret). Releases signed with another key are refused, so
/// changing the key cuts every installed widget off from updates.
const PUBKEY: &str = "RWTmje18kxYxRm2QGfFD616hp3S9uJZvlnSlTKUOqAVnggK6ynelX5nU";

/// The largest installer accepted. An AppImage carries WebKitGTK and its libraries.
const MAX_INSTALLER: u64 = if cfg!(target_os = "linux") { 256 << 20 } else { 64 << 20 };
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
    signature: String,
}

/// The newest release, if it has an installer for this platform. `None`: nothing published.
pub fn latest() -> Result<Option<Release>, String> {
    latest_at(MANIFEST)
}

/// This platform's key in the manifest, e.g. `windows-x86_64`.
fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    format!("{os}-{}", std::env::consts::ARCH)
}

fn latest_at(url: &str) -> Result<Option<Release>, String> {
    let (status, body) = util::http_get(url, &[])?;
    match status {
        200 => {}
        // No release yet, or none with a manifest.
        404 => return Ok(None),
        _ => return Err(format!("GitHub returned HTTP {status}")),
    }
    let v: Value = serde_json::from_str(&body).map_err(|_| "Unexpected update manifest".to_string())?;
    let version = v["version"].as_str().ok_or("Unexpected update manifest")?.trim_start_matches('v');
    let p = &v["platforms"][platform().as_str()];
    Ok(p["url"].as_str().zip(p["signature"].as_str()).map(|(url, signature)| Release {
        version: version.into(),
        url: url.into(),
        signature: signature.into(),
    }))
}

/// Downloads the release's installer. Only one with a valid signature is returned.
pub fn download(r: &Release) -> Result<Vec<u8>, String> {
    let (status, data) = util::http_download(&r.url, MAX_INSTALLER, DOWNLOAD_TIMEOUT)?;
    if status != 200 {
        return Err(format!("Download returned HTTP {status}"));
    }
    verify(&data, &r.signature, &r.version, PUBKEY)?;
    Ok(data)
}

/// Is `signature` (a `.sig` file as `tauri signer sign` writes it: a minisign signature in
/// base64) the key's signature of `data`, made for `version`? The version is in the
/// signature's trusted comment, which the signature covers, so an old installer can't be
/// offered again under a newer version number.
fn verify(data: &[u8], signature: &str, version: &str, pubkey: &str) -> Result<(), String> {
    let bad = || "The update's signature is not valid".to_string();
    let text = base64(signature.trim()).and_then(|b| String::from_utf8(b).ok()).ok_or_else(bad)?;
    let sig = Signature::decode(&text).map_err(|_| bad())?;
    let key = PublicKey::from_base64(pubkey).map_err(|_| bad())?;
    key.verify(data, &sig, false).map_err(|_| bad())?;
    if !sig.trusted_comment().split('\t').any(|f| f.strip_prefix("version:") == Some(version)) {
        return Err(format!("The update is not signed as version {version}"));
    }
    Ok(())
}

/// Standard base64 (padding optional). `None` on anything else.
fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Can this copy update itself? On Windows only one put in place by the installer (which
/// leaves its uninstaller next to the exe), on Linux only an AppImage: not a dev build, an
/// exe run from the build folder or a `.deb` install.
pub fn installed() -> bool {
    if cfg!(debug_assertions) {
        return false;
    }
    if cfg!(windows) {
        return std::env::current_exe().is_ok_and(|p| p.with_file_name("uninstall.exe").exists());
    }
    cfg!(target_os = "linux") && appimage().is_some()
}

/// The AppImage file this copy runs from. Its runtime names it in `APPIMAGE`; the exe itself
/// sits in a temporary mount.
fn appimage() -> Option<std::path::PathBuf> {
    std::env::var_os("APPIMAGE").map(std::path::PathBuf::from).filter(|p| p.is_file())
}

fn temp_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("aiusage-update")
}

/// Removes the installer a previous update left behind.
pub fn cleanup() {
    let _ = std::fs::remove_dir_all(temp_dir());
}

/// Starts the installer. It closes the running widget if it is still there, replaces it and
/// starts the new one, so the caller should exit right away. On Linux the new AppImage
/// replaces the running one here and starts once this process has exited.
pub fn install(installer: &[u8]) -> Result<(), String> {
    if let Some(path) = appimage().filter(|_| cfg!(target_os = "linux")) {
        replace_file(&path, installer)?;
        return start_when_gone(&path);
    }
    let dir = temp_dir();
    let path = dir.join("AiUsage-setup.exe");
    std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, installer)).map_err(|e| e.to_string())?;
    // /S: no UI. /R: start the widget when done. /UPDATE: leave the shortcuts as they are.
    std::process::Command::new(&path)
        .args(["/S", "/R", "/UPDATE"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Couldn't start the installer: {e}"))
}

/// Puts `data` in place of the file at `path` in one step (a rename), keeping its
/// permissions, so the file is never seen half written. A running AppImage can be replaced
/// this way: the old copy keeps running from the file it opened.
fn replace_file(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".aiusage-update");
    let tmp = std::path::PathBuf::from(tmp);
    let result = std::fs::write(&tmp, data)
        .and_then(|_| std::fs::set_permissions(&tmp, std::fs::metadata(path)?.permissions()))
        .and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("Couldn't replace {}: {e}", path.display()))
}

/// Starts the widget at `path` once this process has exited. Started any sooner, the new copy
/// would find this one still holding the single-instance lock and quit at once.
fn start_when_gone(path: &std::path::Path) -> Result<(), String> {
    std::process::Command::new("/bin/sh")
        .args(["-c", r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec "$2""#, "sh"])
        .arg(std::process::id().to_string())
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Couldn't start the new version: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::tests::serve_once;

    /// `FIXTURE` signed for version 9.9.9 with the release key:
    /// `tauri signer sign -f ~/.tauri/aiusage.key --app-version 9.9.9 <file>`.
    const FIXTURE: &[u8] = b"AI Usage update signature fixture\n";
    const FIXTURE_SIG: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVUbWplMThreFl4UnBZb2dudWV4QjRkQXFzK01IL1huMXErSkRnUFY0WGV1Q214NXRxM2dTTTVSYWl6UlBBemlJUm56OWtRa3lkeVdGMWNPNEtOMTVzZU92SDQ0aG1uendrPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk3MzYzNjA4CWZpbGU6Zml4dHVyZS5iaW4JdmVyc2lvbjo5LjkuOQpraWMxZ3MyUHk0K2RON28xTjU4em4veFJDNDVENG5VM2VTL2FMVHJDUlpLNjRoQTgxN2NEbUZXYVJ6RU5aOWtVdndIWDdpSERBN0FCUlBTcDlCdHZEQT09Cg==";

    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    #[test]
    fn base64_decodes_with_and_without_padding() {
        assert_eq!(base64("aGVsbG8=").as_deref(), Some(&b"hello"[..]));
        assert_eq!(base64("aGVsbG8").as_deref(), Some(&b"hello"[..]));
        assert_eq!(base64("+/8=").as_deref(), Some(&[0xfb, 0xff][..]));
        assert_eq!(base64("").as_deref(), Some(&[][..]));
        assert!(base64("aGVs bG8=").is_none());
    }

    #[test]
    fn signature_of_the_release_key_accepted() {
        assert_eq!(verify(FIXTURE, FIXTURE_SIG, "9.9.9", PUBKEY), Ok(()));
    }

    #[test]
    fn changed_file_wrong_version_or_other_key_refused() {
        let invalid = Err("The update's signature is not valid".to_string());
        assert_eq!(verify(b"AI Usage update signature fixture!\n", FIXTURE_SIG, "9.9.9", PUBKEY), invalid);
        assert_eq!(verify(FIXTURE, "not a signature", "9.9.9", PUBKEY), invalid);
        assert_eq!(verify(FIXTURE, "", "9.9.9", PUBKEY), invalid);
        // minisign's own test key: a well-formed key that didn't sign this.
        let other = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        assert_eq!(verify(FIXTURE, FIXTURE_SIG, "9.9.9", other), invalid);
        // The same installer announced as a newer version than the one it was signed as.
        let e = verify(FIXTURE, FIXTURE_SIG, "9.9.10", PUBKEY).unwrap_err();
        assert!(e.contains("9.9.10"), "{e}");
    }

    #[test]
    fn manifest_read_for_this_platform() {
        let body = leak(format!(
            r#"{{"version":"v1.2.3","notes":"","platforms":{{"{}":{{"signature":"c2ln","url":"https://example.test/setup.exe"}},"other-arch":{{"signature":"x","url":"y"}}}}}}"#,
            platform()
        ));
        let (base, server) = serve_once("200 OK", body);
        let r = latest_at(&format!("{base}/latest.json")).unwrap().unwrap();
        assert!(server.join().unwrap().starts_with("GET /latest.json "));
        assert_eq!(
            r,
            Release { version: "1.2.3".into(), url: "https://example.test/setup.exe".into(), signature: "c2ln".into() }
        );
    }

    #[test]
    fn manifest_without_a_release_or_this_platform_is_no_update() {
        let (base, server) = serve_once("404 Not Found", "Not Found");
        assert_eq!(latest_at(&base), Ok(None));
        server.join().unwrap();
        let (base, server) = serve_once("200 OK", r#"{"version":"1.2.3","platforms":{"plan9-mips":{"signature":"x","url":"y"}}}"#);
        assert_eq!(latest_at(&base), Ok(None));
        server.join().unwrap();
    }

    #[test]
    fn manifest_errors_reported() {
        let (base, server) = serve_once("503 Service Unavailable", "");
        assert_eq!(latest_at(&base), Err("GitHub returned HTTP 503".into()));
        server.join().unwrap();
        for body in ["<html>", r#"{"platforms":{}}"#] {
            let (base, server) = serve_once("200 OK", body);
            assert_eq!(latest_at(&base), Err("Unexpected update manifest".into()));
            server.join().unwrap();
        }
    }

    #[test]
    fn download_returns_only_a_signed_installer() {
        let release = |url: String, version: &str| Release { version: version.into(), url, signature: FIXTURE_SIG.into() };
        let (base, server) = serve_once("200 OK", std::str::from_utf8(FIXTURE).unwrap());
        assert_eq!(download(&release(format!("{base}/setup.exe"), "9.9.9")).as_deref(), Ok(FIXTURE));
        assert!(server.join().unwrap().starts_with("GET /setup.exe "));

        let (base, server) = serve_once("200 OK", "something else");
        assert_eq!(download(&release(base, "9.9.9")), Err("The update's signature is not valid".into()));
        server.join().unwrap();

        let (base, server) = serve_once("404 Not Found", "");
        assert_eq!(download(&release(base, "9.9.9")), Err("Download returned HTTP 404".into()));
        server.join().unwrap();
    }

    #[test]
    fn replaced_file_gets_new_content_and_keeps_its_permissions() {
        let dir = std::env::temp_dir().join(format!("aiusage-replace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("AI_Usage.AppImage");
        std::fs::write(&path, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let before = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(replace_file(&path, b"new version"), Ok(()));
        assert_eq!(std::fs::read(&path).unwrap(), b"new version");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions(), before);
        // Nothing left beside it.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // A file that isn't there: an error, and still nothing left behind.
        assert!(replace_file(&dir.join("missing"), b"x").is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The real manifest: reachable, and whatever release it announces downloads and carries
    /// the release key's signature. `AIUSAGE_MANIFEST` points it at another manifest, e.g.
    /// one served from a local folder before it is published.
    #[test]
    #[ignore]
    fn live_self_update() {
        let url = std::env::var("AIUSAGE_MANIFEST").unwrap_or_else(|_| MANIFEST.into());
        match latest_at(&url).expect("the release manifest") {
            None => println!("no release with a manifest for {} yet", platform()),
            Some(r) => {
                println!("latest release: {} (this build: {VERSION})", r.version);
                let data = download(&r).expect("a signed installer");
                println!("installer: {} bytes, signature ok", data.len());
            }
        }
    }
}
