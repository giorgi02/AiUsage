#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod gate;
mod menuicons;
mod net;
mod providers;
mod selfupdate;
mod util;

use providers::Provider;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use tauri::image::Image;
use tauri::menu::{IconMenuItem, Menu, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, State, Theme, WebviewWindow, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

const VERSION_CHECK_EVERY: Duration = Duration::from_secs(3600);
/// No input for this long (or a locked session): stop polling until the user is back.
const IDLE_PAUSE_SECS: u64 = 10 * 60;
/// How often to look for the user's return while paused (one cheap syscall).
const IDLE_CHECK: Duration = Duration::from_secs(15);
/// Seconds between looks for a newer version of the widget itself, and until the next look
/// after one that failed.
const SELF_CHECK_EVERY: i64 = 6 * 3600;
const SELF_CHECK_RETRY: i64 = 15 * 60;
/// An update that was started but didn't take (the same version is still on offer) is not
/// started again on its own for this long, so a broken installer can't restart the widget
/// in a loop.
const SELF_INSTALL_RETRY: i64 = 24 * 3600;

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Config {
    x: Option<i32>,
    y: Option<i32>,
    /// Seconds between usage refreshes (min 60, default 180).
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_secs: Option<u64>,
    /// Float above other windows instead of sitting on the desktop.
    #[serde(default)]
    on_top: bool,
    /// Lay the icons out in a row instead of a column.
    #[serde(default)]
    horizontal: bool,
    /// Agents shown on the widget, in order. `None` (never set in the admin window): the
    /// installed ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agents: Option<Vec<String>>,
    /// Install new versions of the widget without asking. Missing: yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_update: Option<bool>,
    /// The version whose installer was last started, and when (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    update_tried: Option<(String, i64)>,
}

fn apply_on_top(window: &WebviewWindow, on_top: bool) {
    let _ = window.set_always_on_bottom(!on_top);
    let _ = window.set_always_on_top(on_top);
}

#[derive(Default)]
struct Ui {
    shown: bool,
    /// The popup's part of the window is visible.
    open: bool,
    /// The bar's top-left on screen in physical px. This is what the config stores.
    pos: Option<(i32, i32)>,
    /// Where the bar sits inside the window, physical px: not (0, 0) when the window
    /// extends to the left of the bar or above it.
    off: (i32, i32),
    /// The bar's rectangle inside the window, physical px: left, top, right, bottom.
    bar: [i32; 4],
}

struct Shared {
    providers: Mutex<Vec<Provider>>,
    /// Wakes the worker. `true`: refresh everything now, ignoring activity gating, and
    /// re-check versions. `false`: just run the next (gated) cycle now.
    wake_tx: mpsc::Sender<bool>,
    ui: Mutex<Ui>,
    cfg: Mutex<Config>,
    cfg_path: PathBuf,
    /// The widget was hidden from the tray: nobody sees the numbers, so nothing is fetched.
    hidden: AtomicBool,
    /// Bumped by every user move of the window.
    save_gen: AtomicU64,
    /// A thread is waiting for the window to come to rest to save its position.
    saving: AtomicBool,
}

impl Shared {
    fn refresh_now(&self) {
        let _ = self.wake_tx.send(true);
    }
    fn save_cfg(&self) {
        // The lock is held across the write so two saves can't interleave in the file.
        let c = self.cfg.lock().unwrap();
        if let Some(d) = self.cfg_path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(b) = serde_json::to_vec_pretty(&*c) {
            // Via a temp file, so a crash or power loss mid-write can't leave half a config.
            let tmp = self.cfg_path.with_extension("json.tmp");
            if std::fs::write(&tmp, &b).is_err() || std::fs::rename(&tmp, &self.cfg_path).is_err() {
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::write(&self.cfg_path, b);
            }
        }
    }
}

/// Reads the config file. One that can't be parsed is kept aside as `config.json.bad`
/// (the next save replaces it with the defaults), so the settings in it aren't lost.
fn load_cfg(path: &std::path::Path) -> Config {
    let Ok(b) = std::fs::read(path) else { return Config::default() };
    serde_json::from_slice(&b).unwrap_or_else(|_| {
        let _ = std::fs::write(path.with_extension("json.bad"), &b);
        Config::default()
    })
}

/// "Refresh now": marks every agent on the widget as loading (the popup's refresh button
/// spins until its fetch is done) and wakes the worker to fetch them all.
fn refresh_all(app: &AppHandle) {
    let s = app.state::<Shared>();
    let changed = {
        let mut list = s.providers.lock().unwrap();
        let mut changed = false;
        for p in list.iter_mut().filter(|p| p.enabled && p.installed && p.limits_supported) {
            changed |= !p.loading;
            p.loading = true;
        }
        changed
    };
    if changed {
        emit(app);
    }
    s.refresh_now();
}

/// With no agents picked yet, an installed agent is shown. Called with the provider list
/// locked, so it reads the pick at that moment: one saved by `set_agents` while a fetch
/// was running is never overridden by its result.
fn show_if_auto(app: &AppHandle, p: &mut Provider) {
    if app.state::<Shared>().cfg.lock().unwrap().agents.is_none() {
        p.enabled = p.installed;
    }
}

fn emit(app: &AppHandle) {
    let list = app.state::<Shared>().providers.lock().unwrap().clone();
    let _ = app.emit("snapshot", list);
}

/// Applies `f` to one provider and pushes a snapshot, unless nothing actually changed.
fn with_provider(app: &AppHandle, id: &str, f: impl FnOnce(&mut Provider)) {
    let changed = {
        let s = app.state::<Shared>();
        let mut list = s.providers.lock().unwrap();
        match list.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                let before = p.clone();
                f(p);
                *p != before
            }
            None => false,
        }
    };
    if changed {
        emit(app);
    }
}

// ---------------------------------------------------------------- background polling

fn worker(app: AppHandle, rx: mpsc::Receiver<bool>) {
    let mut last_versions: Option<Instant> = None;
    let mut gates: HashMap<String, gate::Gate> = {
        let s = app.state::<Shared>();
        let list = s.providers.lock().unwrap();
        list.iter().map(|p| (p.id.clone(), gate::Gate::default())).collect()
    };
    // A "Refresh now" click (or the first cycle) bypasses activity gating.
    let mut force = true;
    loop {
        let s = app.state::<Shared>();
        let every = Duration::from_secs(s.cfg.lock().unwrap().refresh_secs.unwrap_or(180).max(60));
        // Nobody is looking while the widget is hidden or the user is idle/locked out.
        let hidden = s.hidden.load(Ordering::Relaxed);
        let paused = !force && (hidden || util::idle_secs() >= IDLE_PAUSE_SECS);
        if !paused {
            let versions = last_versions.is_none_or(|t| t.elapsed() >= VERSION_CHECK_EVERY);
            if versions {
                last_versions = Some(Instant::now());
            }
            cycle(&app, versions, force, &mut gates);
            force = false;
            if util::now() >= app.state::<SelfUpdate>().next.load(Ordering::Relaxed) {
                check_self(&app, false);
            }
        }

        let woken = if paused && hidden {
            // Showing the widget again (or "Refresh now") sends a wake-up: no need to poll.
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(if paused { IDLE_CHECK } else { every })
        };
        match woken {
            Ok(mut refresh) => {
                // Coalesce clicks that piled up while the cycle was running.
                while let Ok(more) = rx.try_recv() {
                    refresh |= more;
                }
                if refresh {
                    last_versions = None;
                    force = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Earliest reset time still ahead of `now`: when it passes, the numbers jump back up.
fn next_reset(groups: &[providers::Group], now: i64) -> Option<i64> {
    groups.iter().flat_map(|g| &g.windows).filter_map(|w| w.resets_at).filter(|&t| t > now).min()
}

fn cycle(app: &AppHandle, versions: bool, force: bool, gates: &mut HashMap<String, gate::Gate>) {
    let agents = app.state::<Shared>().cfg.lock().unwrap().agents.clone();
    std::thread::scope(|scope| {
        for (id, gate) in gates.iter_mut() {
            let id = id.as_str();
            let installed = util::find_bin(id).is_some();
            if agents.as_ref().is_some_and(|a| !a.iter().any(|x| x == id)) {
                // Not on the widget: nothing is fetched. Its old numbers are dropped and
                // its gate forgotten, so adding it back fetches it fresh at once.
                *gate = gate::Gate::default();
                with_provider(app, id, |p| {
                    p.installed = installed;
                    p.enabled = false;
                    p.loading = true;
                    p.plan = None;
                    p.groups.clear();
                    p.error = None;
                    p.updated_at = None;
                });
                continue;
            }
            let now = util::now();
            let sig = gate::activity(id);
            // Just added (or the first cycle), or the last check failed: its version is
            // wanted too.
            let versions = versions || gate.is_new() || gate.version_due(now);
            let fetch = installed && providers::has_limits(id) && gate.due(now, sig, gate::policy(id), force);
            if !fetch && !(installed && versions) {
                // Not installed, or nothing new since the last good fetch (keep showing
                // it): settled right here, without a thread.
                with_provider(app, id, |p| {
                    p.installed = installed;
                    show_if_auto(app, p);
                    p.loading = false;
                });
                continue;
            }
            // Everything else talks to the network or a CLI: one thread per provider, so a
            // slow one doesn't hold up the others.
            scope.spawn(move || {
                let limits = fetch.then(|| providers::fetch_limits(id));
                if let Some(l) = &limits {
                    let reset = l.as_ref().ok().and_then(|l| next_reset(&l.groups, now));
                    gate.record(now, sig, l.is_ok(), reset);
                }
                let now = util::now();
                with_provider(app, id, |p| {
                    p.installed = true;
                    show_if_auto(app, p);
                    p.loading = false;
                    match limits {
                        Some(Ok(l)) => {
                            if l.plan.is_some() {
                                p.plan = l.plan;
                            }
                            p.groups = l.groups;
                            p.error = None;
                            p.updated_at = Some(now);
                        }
                        // Keep the last good numbers, just flag the error.
                        Some(Err(e)) => p.error = Some(e),
                        None => {}
                    }
                });
                if versions {
                    let v = providers::fetch_version(id);
                    gate.record_version(util::now(), v.error.is_none());
                    with_provider(app, id, |p| apply_version(p, v));
                }
            });
        }
    });
}

fn apply_version(p: &mut Provider, v: providers::VersionInfo) {
    if v.current.is_some() {
        p.version = v.current;
    }
    // A failed check (offline, say) keeps the last known newest version, so a pending
    // update stays offered instead of disappearing until the next good check.
    if v.latest.is_some() {
        p.latest = v.latest;
    }
    p.update_available = providers::update_available(p.latest.as_deref(), p.version.as_deref());
    p.version_error = v.error;
}

// ---------------------------------------------------------------- the widget's own updates

struct SelfUpdate {
    /// The tray menu's first line: the version and what the last check found.
    status: IconMenuItem<tauri::Wry>,
    /// A check (or download) is running.
    busy: AtomicBool,
    /// When the worker should check next (Unix seconds).
    next: AtomicI64,
}

/// Looks for a newer version of the widget on its own thread and installs it. `manual` (the
/// tray's "Check for updates"): even with automatic updates off.
fn check_self(app: &AppHandle, manual: bool) {
    if app.state::<SelfUpdate>().busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let st = app.state::<SelfUpdate>();
        let say = |text: &str| {
            let _ = st.status.set_text(format!("AI Usage {} — {text}", selfupdate::VERSION));
        };
        if manual {
            say("checking…");
        }
        let result = self_update(&app, manual, &say);
        let wait = if result.is_ok() { SELF_CHECK_EVERY } else { SELF_CHECK_RETRY };
        st.next.store(util::now() + wait, Ordering::Relaxed);
        say(&result.unwrap_or_else(|e| format!("update failed: {e}")));
        st.busy.store(false, Ordering::SeqCst);
    });
}

/// One check. Ok: what to show in the tray menu.
fn self_update(app: &AppHandle, manual: bool, say: &dyn Fn(&str)) -> Result<String, String> {
    let newer = selfupdate::latest()?.filter(|r| util::is_newer(&r.version, selfupdate::VERSION));
    let Some(release) = newer else {
        selfupdate::cleanup();
        return Ok("up to date".into());
    };
    let available = format!("{} available", release.version);
    if !selfupdate::installed() {
        return Ok(available);
    }
    let s = app.state::<Shared>();
    if !manual {
        let c = s.cfg.lock().unwrap();
        let now = util::now();
        let tried = c.update_tried.as_ref().is_some_and(|(v, at)| *v == release.version && now - at < SELF_INSTALL_RETRY);
        if c.auto_update == Some(false) || tried {
            return Ok(available);
        }
    }
    say(&format!("downloading {}…", release.version));
    let installer = selfupdate::download(&release)?;
    s.cfg.lock().unwrap().update_tried = Some((release.version.clone(), util::now()));
    s.save_cfg();
    selfupdate::install(&installer)?;
    // The installer replaces the exe and starts the new one.
    app.exit(0);
    Ok(format!("installing {}…", release.version))
}

// ---------------------------------------------------------------- commands

#[tauri::command]
fn get_snapshot(state: State<Shared>) -> Vec<Provider> {
    state.providers.lock().unwrap().clone()
}

#[tauri::command]
fn refresh(app: AppHandle) {
    refresh_all(&app);
}

/// Sets the agents shown on the widget, in order, and returns the new provider list.
#[tauri::command]
fn set_agents(app: AppHandle, ids: Vec<String>) -> Vec<Provider> {
    let ids = providers::sanitize_agents(&ids);
    let s = app.state::<Shared>();
    s.cfg.lock().unwrap().agents = Some(ids.clone());
    s.save_cfg();
    let (list, added) = {
        let mut list = s.providers.lock().unwrap();
        let added = list.iter().any(|p| !p.enabled && ids.contains(&p.id));
        providers::apply_agents(&mut list, Some(&ids));
        (list.clone(), added)
    };
    let _ = app.emit("snapshot", &list);
    // A newly added agent is fetched now. Reordering or removing needs no fetch (the next
    // cycle drops a removed one's numbers), and waking anyway would call the ungated
    // sources (Claude) on every click.
    if added {
        let _ = s.wake_tx.send(false);
    }
    list
}

/// Opens the agents window, or brings it to the front. It is built on demand and destroyed
/// when closed, so it costs nothing the rest of the time.
fn show_admin(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("admin") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let mut b = tauri::WebviewWindowBuilder::new(app, "admin", tauri::WebviewUrl::App("admin.html".into()))
        .title("AI Usage — Manage")
        // Fits the agent lists with the settings folded; unfolded, the page scrolls.
        .inner_size(400.0, 600.0)
        .resizable(false)
        .maximizable(false)
        .center()
        .theme(Some(tauri::Theme::Dark))
        .background_color(tauri::window::Color(15, 15, 17, 255));
    // WebView2 windows sharing one profile must be started with the same browser arguments.
    if let Some(args) = app.config().app.windows.first().and_then(|w| w.additional_browser_args.clone()) {
        b = b.additional_browser_args(&args);
    }
    let _ = b.build();
}

/// Async: building a window from a synchronous command deadlocks on Windows.
#[tauri::command]
async fn open_admin(app: AppHandle) {
    show_admin(&app);
}

/// The widget's switches in the agents window.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    visible: bool,
    on_top: bool,
    horizontal: bool,
    auto_update: bool,
    /// Started at sign-in (the autostart plugin's entry, not our config).
    autostart: bool,
}

#[tauri::command]
fn get_settings(app: AppHandle) -> Settings {
    settings_of(&app)
}

fn settings_of(app: &AppHandle) -> Settings {
    let s = app.state::<Shared>();
    let c = s.cfg.lock().unwrap();
    Settings {
        visible: !s.hidden.load(Ordering::Relaxed),
        on_top: c.on_top,
        horizontal: c.horizontal,
        auto_update: c.auto_update != Some(false),
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
    }
}

/// Turns one of the agents window's switches on or off and returns them all.
#[tauri::command]
fn set_setting(app: AppHandle, state: State<Shared>, key: String, on: bool) -> Settings {
    match key.as_str() {
        "visible" => set_visible(&app, on),
        "onTop" => {
            state.cfg.lock().unwrap().on_top = on;
            state.save_cfg();
            if let Some(w) = app.get_webview_window("main") {
                apply_on_top(&w, on);
            }
        }
        "horizontal" => {
            state.cfg.lock().unwrap().horizontal = on;
            state.save_cfg();
            // The page re-lays itself out and reports the new size via set_stage.
            let _ = app.emit("orientation", on);
        }
        "autoUpdate" => {
            state.cfg.lock().unwrap().auto_update = Some(on);
            state.save_cfg();
        }
        "autostart" => {
            let al = app.autolaunch();
            let _ = if on { al.enable() } else { al.disable() };
        }
        _ => {}
    }
    settings_of(&app)
}

/// Shows or hides the widget. The worker rests while it's hidden and catches up when it's
/// back.
fn set_visible(app: &AppHandle, on: bool) {
    let s = app.state::<Shared>();
    if s.hidden.swap(!on, Ordering::Relaxed) == !on {
        return;
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = if on { w.show() } else { w.hide() };
    }
    if on {
        let _ = s.wake_tx.send(false);
    }
}

#[tauri::command]
fn run_update(app: AppHandle, id: String) {
    // A second click can arrive before the page has redrawn the button as "Updating…".
    let mut started = false;
    with_provider(&app, &id, |p| {
        if !p.updating {
            p.updating = true;
            p.update_error = None;
            started = true;
        }
    });
    if !started {
        return;
    }
    std::thread::spawn(move || {
        let result = providers::run_update(&id);
        let v = providers::fetch_version(&id);
        with_provider(&app, &id, |p| {
            p.updating = false;
            p.update_error = result.err();
            apply_version(p, v);
        });
    });
}

fn set_bounds(window: &WebviewWindow, x: i32, y: i32, w: u32, h: u32) {
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        #[link(name = "user32")]
        extern "system" {
            fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        }
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        // One call, so the window is never seen moved but not yet resized.
        unsafe { SetWindowPos(hwnd.0 as isize, 0, x, y, w as i32, h as i32, SWP_NOZORDER | SWP_NOACTIVATE) };
        return;
    }
    let _ = window.set_position(PhysicalPosition::new(x, y));
    let _ = window.set_size(PhysicalSize::new(w, h));
}

/// Makes these rectangles (window coordinates in physical px: left, top, right, bottom) the
/// only part of the window that exists: the rest is neither drawn nor hit by the mouse.
/// Unlike a move or resize this takes effect in one step and the page doesn't have to
/// repaint, so nothing flickers. On Linux only the mouse is limited (GTK's input shape, on
/// X11 and Wayland): the rest of the window is transparent anyway, since the page draws
/// nothing there. macOS has no such thing yet: there the whole window catches clicks.
fn set_region(window: &WebviewWindow, rects: &[[i32; 4]]) {
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        #[link(name = "gdi32")]
        extern "system" {
            fn CreateRectRgn(l: i32, t: i32, r: i32, b: i32) -> isize;
            fn CombineRgn(dst: isize, a: isize, b: isize, mode: i32) -> i32;
            fn DeleteObject(obj: isize) -> i32;
        }
        #[link(name = "user32")]
        extern "system" {
            fn SetWindowRgn(hwnd: isize, rgn: isize, redraw: i32) -> i32;
        }
        const RGN_OR: i32 = 2;
        unsafe {
            let all = CreateRectRgn(0, 0, 0, 0);
            for r in rects {
                let one = CreateRectRgn(r[0], r[1], r[2], r[3]);
                CombineRgn(all, all, one, RGN_OR);
                DeleteObject(one);
            }
            // The system owns the region from here on, unless the call failed.
            if SetWindowRgn(hwnd.0 as isize, all, 1) == 0 {
                DeleteObject(all);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        // GTK may only be touched on its own thread; commands run elsewhere.
        let (w, rects) = (window.clone(), rects.to_vec());
        let _ = window.run_on_main_thread(move || {
            use gtk::prelude::WidgetExt;
            let Ok(gw) = w.gtk_window() else { return };
            // GTK counts in its own (integer-scaled) px; keep every edge pixel of the rects.
            let sf = gw.scale_factor().max(1);
            let floor = |v: i32| v.div_euclid(sf);
            let ceil = |v: i32| -((-v).div_euclid(sf));
            let parts: Vec<_> = rects
                .iter()
                .map(|r| {
                    let (l, t) = (floor(r[0]), floor(r[1]));
                    gtk::cairo::RectangleInt::new(l, t, ceil(r[2]) - l, ceil(r[3]) - t)
                })
                .collect();
            gw.input_shape_combine_region(Some(&gtk::cairo::Region::create_rectangles(&parts)));
        });
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = (window, rects);
}

/// Keeps Windows from painting a title bar into the widget. The window is undecorated, but
/// tao still gives it `WS_CAPTION` and writes its styles again whenever a window flag
/// changes (show, hide, on top). A window with a region (`set_region`) loses its DWM frame,
/// and Windows then paints a basic-theme caption (icon and title) over the top of the page.
/// So the caption styles are dropped from every style change, not just once. That alone isn't
/// enough: `WM_NCACTIVATE` (the window gaining or losing activation, e.g. on a click elsewhere
/// or a screen lock) paints the caption even without `WS_CAPTION`, so it is passed on with
/// lParam -1, which tells `DefWindowProc` not to repaint the non-client area. Call it on the
/// window's own thread (setup).
fn keep_frameless(window: &WebviewWindow) {
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        #[repr(C)]
        struct StyleStruct {
            _old: u32,
            new: u32,
        }
        type SubclassProc = unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize;
        #[link(name = "comctl32")]
        extern "system" {
            fn SetWindowSubclass(hwnd: isize, proc_: SubclassProc, id: usize, data: usize) -> i32;
            fn DefSubclassProc(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
        }
        #[link(name = "user32")]
        extern "system" {
            fn GetWindowLongW(hwnd: isize, index: i32) -> i32;
            fn SetWindowLongW(hwnd: isize, index: i32, value: i32) -> i32;
            fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        }
        const WM_STYLECHANGING: u32 = 0x007C;
        const WM_NCACTIVATE: u32 = 0x0086;
        const GWL_STYLE: i32 = -16;
        const CAPTION: u32 = 0x00C0_0000 | 0x0008_0000; // WS_CAPTION | WS_SYSMENU
        // SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED
        const REFRAME: u32 = 0x0001 | 0x0002 | 0x0004 | 0x0010 | 0x0020;
        unsafe extern "system" fn no_caption(hwnd: isize, msg: u32, wp: usize, lp: isize, _: usize, _: usize) -> isize {
            if msg == WM_STYLECHANGING && wp as i32 == GWL_STYLE {
                (*(lp as *mut StyleStruct)).new &= !CAPTION;
            }
            let lp = if msg == WM_NCACTIVATE { -1 } else { lp };
            DefSubclassProc(hwnd, msg, wp, lp)
        }
        let h = hwnd.0 as isize;
        unsafe {
            SetWindowSubclass(h, no_caption, 0x4149_5553, 0);
            let style = GetWindowLongW(h, GWL_STYLE) as u32;
            if style & CAPTION != 0 {
                SetWindowLongW(h, GWL_STYLE, (style & !CAPTION) as i32);
                SetWindowPos(h, 0, 0, 0, 0, 0, REFRAME);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

/// While the widget is just a column of rings, ask WebView2 to trim its memory.
fn set_memory_low(window: &WebviewWindow, low: bool) {
    #[cfg(windows)]
    let _ = window.with_webview(move |wv| {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        };
        use windows_core::Interface;
        let level = if low {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
        } else {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
        };
        unsafe {
            if let Ok(core) = wv.controller().CoreWebView2() {
                if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                    let _ = core19.SetMemoryUsageTargetLevel(level);
                }
            }
        }
    });
    #[cfg(not(windows))]
    let _ = (window, low);
}

fn scale(window: &WebviewWindow) -> f64 {
    window.scale_factor().unwrap_or(1.0)
}

fn px(v: f64, sf: f64) -> u32 {
    (v * sf).round().max(1.0) as u32
}

fn on_some_monitor(window: &WebviewWindow, x: i32, y: i32) -> bool {
    window.available_monitors().unwrap_or_default().iter().any(|m| {
        let (p, s) = (m.position(), m.size());
        x >= p.x && y >= p.y && x < p.x + s.width as i32 - 20 && y < p.y + s.height as i32 - 20
    })
}

/// The monitor containing physical point (x, y), else the window's current one.
fn monitor_at(window: &WebviewWindow, x: i32, y: i32) -> Option<tauri::Monitor> {
    let hit = window.available_monitors().unwrap_or_default().into_iter().find(|m| {
        let (p, s) = (m.position(), m.size());
        x >= p.x && y >= p.y && x < p.x + s.width as i32 && y < p.y + s.height as i32
    });
    hit.or_else(|| window.current_monitor().ok().flatten())
}

fn default_pos(window: &WebviewWindow, w: f64, sf: f64) -> (i32, i32) {
    match window.primary_monitor().ok().flatten() {
        Some(m) => {
            let (p, s) = (m.position(), m.size());
            (p.x + s.width as i32 - ((w + 24.0) * sf) as i32, p.y + (160.0 * sf) as i32)
        }
        None => (100, 100),
    }
}

/// Where the bar sits inside a `stage` window that extends to the left of it and/or above
/// it: its offset, and its rectangle (left, top, right, bottom). Sizes in logical px,
/// results in physical px. The page pins the bar to the window's right/bottom edge then.
fn bar_in_stage(bar: (f64, f64), stage: (f64, f64), left: bool, up: bool, sf: f64) -> ((i32, i32), [i32; 4]) {
    let off = (
        if left { px(stage.0, sf) as i32 - px(bar.0, sf) as i32 } else { 0 },
        if up { px(stage.1, sf) as i32 - px(bar.1, sf) as i32 } else { 0 },
    );
    let l = if left { px(stage.0, sf) as f64 - bar.0 * sf } else { 0.0 };
    let t = if up { px(stage.1, sf) as f64 - bar.1 * sf } else { 0.0 };
    (off, physical_rect([l / sf, t / sf, l / sf + bar.0, t / sf + bar.1], sf))
}

/// A logical-px rectangle (left, top, right, bottom) as the physical pixels it touches.
fn physical_rect(r: [f64; 4], sf: f64) -> [i32; 4] {
    // The epsilon keeps an edge that lies on a pixel boundary from claiming one more pixel.
    let (lo, hi) = (|v: f64| (v * sf + 1e-6).floor() as i32, |v: f64| (v * sf - 1e-6).ceil() as i32);
    [lo(r[0]), lo(r[1]), hi(r[2]), hi(r[3])]
}

/// The bar's place on screen, clamped into its monitor's work area so that a new bar size
/// (e.g. after switching orientation) can't leave it off-screen. The first call picks the
/// saved position, or the default one.
fn bar_pos(window: &WebviewWindow, state: &Shared, ui: &mut Ui, bar: (f64, f64), sf: f64) -> (i32, i32) {
    let (mut x, mut y) = ui.pos.unwrap_or_else(|| {
        let saved = {
            let cfg = state.cfg.lock().unwrap();
            cfg.x.zip(cfg.y)
        };
        let saved = saved.filter(|&(x, y)| on_some_monitor(window, x, y));
        let pos = saved.unwrap_or_else(|| default_pos(window, bar.0, sf));
        ui.pos = Some(pos);
        pos
    });
    if let Some(m) = monitor_at(window, x, y) {
        let wa = m.work_area();
        x = x.min(wa.position.x + wa.size.width as i32 - px(bar.0, sf) as i32).max(wa.position.x);
        y = y.min(wa.position.y + wa.size.height as i32 - px(bar.1, sf) as i32).max(wa.position.y);
    }
    (x, y)
}

/// What the page asks the window to hold, in logical px: the `bw`×`bh` bar, and `w`×`h`
/// for the bar together with the largest popup.
#[derive(Clone, Copy, Deserialize)]
struct Stage {
    bw: f64,
    bh: f64,
    w: f64,
    h: f64,
}

/// Which way must the window extend from the bar: `(left, up)`. It extends left/up only
/// when there isn't enough room on the right/below.
#[tauri::command]
fn plan_stage(window: WebviewWindow, state: State<Shared>, stage: Stage) -> (bool, bool) {
    let Stage { bw, bh, w, h } = stage;
    let sf = scale(&window);
    let (x, y) = bar_pos(&window, &state, &mut state.ui.lock().unwrap(), (bw, bh), sf);
    match monitor_at(&window, x, y) {
        Some(m) => {
            let wa = m.work_area();
            let left = x + px(w, sf) as i32 > wa.position.x + wa.size.width as i32;
            let up = y + px(h, sf) as i32 > wa.position.y + wa.size.height as i32;
            (left, up)
        }
        None => (false, false),
    }
}

/// Gives the window its size: room for the bar and the largest popup, extending from the
/// bar the way `plan_stage` said. Only the bar is visible afterwards (`set_shape`
/// adds the popup). The first call also places and shows the window.
#[tauri::command]
fn set_stage(window: WebviewWindow, state: State<Shared>, stage: Stage, left: bool, up: bool) {
    let Stage { bw, bh, w, h } = stage;
    let sf = scale(&window);
    let (pos, off, bar, first) = {
        let mut ui = state.ui.lock().unwrap();
        let pos = bar_pos(&window, &state, &mut ui, (bw, bh), sf);
        let (off, bar) = bar_in_stage((bw, bh), (w, h), left, up, sf);
        // Before the window moves: `on_moved` then reads this move as the bar staying put.
        ui.pos = Some(pos);
        ui.off = off;
        ui.bar = bar;
        let first = !ui.shown;
        ui.shown = true;
        (pos, off, bar, first)
    };
    set_bounds(&window, pos.0 - off.0, pos.1 - off.1, px(w, sf), px(h, sf));
    set_region(&window, &[bar]);
    if first {
        let _ = window.show();
        // Until the first hover the widget is only the icon bar: trim from the start.
        set_memory_low(&window, true);
    }
}

/// Makes these parts of the window visible next to the bar: the popup and the strip that
/// joins it to the bar (logical px: left, top, right, bottom). None: only the bar.
#[tauri::command]
fn set_shape(window: WebviewWindow, state: State<Shared>, rects: Vec<[f64; 4]>) {
    let sf = scale(&window);
    let (bar, toggled) = {
        let mut ui = state.ui.lock().unwrap();
        let toggled = ui.open == rects.is_empty();
        ui.open = !rects.is_empty();
        (ui.bar, toggled)
    };
    let mut all = vec![bar];
    all.extend(rects.iter().map(|&r| physical_rect(r, sf)));
    set_region(&window, &all);
    if toggled {
        set_memory_low(&window, rects.is_empty());
    }
}

#[tauri::command]
fn get_horizontal(state: State<Shared>) -> bool {
    state.cfg.lock().unwrap().horizontal
}

#[tauri::command]
fn start_drag(window: WebviewWindow) {
    let _ = window.start_dragging();
}

// ---------------------------------------------------------------- window position persistence

fn on_moved(app: &AppHandle, x: i32, y: i32) {
    let s = app.state::<Shared>();
    {
        let mut ui = s.ui.lock().unwrap();
        // The window may extend to the left of the bar and above it: the bar is what counts.
        let pos = (x + ui.off.0, y + ui.off.1);
        // Only user moves count: not our own `set_stage` (which leaves the bar on `pos`),
        // nor the (-32000, -32000) Windows reports for a minimized window.
        if !ui.shown || ui.pos == Some(pos) || x <= -32000 {
            return;
        }
        ui.pos = Some(pos);
    }
    s.save_gen.fetch_add(1, Ordering::SeqCst);
    // A drag fires this many times a second: one thread waits for the window to rest.
    if s.saving.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let s = app.state::<Shared>();
        loop {
            let gen = s.save_gen.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(800));
            if s.save_gen.load(Ordering::SeqCst) == gen {
                break;
            }
        }
        // Cleared before `pos` is read, so a move from here on starts a new saver.
        s.saving.store(false, Ordering::SeqCst);
        // The popup may have to open the other way at the new place: the page asks again.
        let _ = app.emit("moved", ());
        let pos = s.ui.lock().unwrap().pos;
        let Some((x, y)) = pos else { return };
        {
            let mut c = s.cfg.lock().unwrap();
            if (c.x, c.y) == (Some(x), Some(y)) {
                return;
            }
            c.x = Some(x);
            c.y = Some(y);
        }
        s.save_cfg();
    });
}

// ---------------------------------------------------------------- tray

/// The tray items that carry a drawn icon, to repaint it when the system theme changes.
struct TrayIcons(Vec<(IconMenuItem<tauri::Wry>, menuicons::Icon)>);

/// A menu icon in the colour of the menu's text.
fn menu_icon(icon: menuicons::Icon, theme: Theme) -> Image<'static> {
    let ink = if theme == Theme::Light { [26, 26, 26] } else { [242, 242, 242] };
    Image::new_owned(menuicons::render(icon, ink), menuicons::SIZE, menuicons::SIZE)
}

/// The tray menu follows the system's app theme, as the widget window (no theme of its
/// own) does.
fn system_theme(app: &AppHandle) -> Theme {
    app.get_webview_window("main").and_then(|w| w.theme().ok()).unwrap_or(Theme::Light)
}

/// Repaints the tray's icons for a new system theme.
fn retheme_tray(app: &AppHandle, theme: Theme) {
    if let Some(icons) = app.try_state::<TrayIcons>() {
        for (item, icon) in &icons.0 {
            let _ = item.set_icon(Some(menu_icon(icon, theme)));
        }
    }
}

/// The app's own icon at menu size, for the version line: the exe's icon resource, which
/// holds a 16×16 picture, so it isn't scaled down.
#[cfg(windows)]
fn app_menu_icon() -> Option<Image<'static>> {
    Image::from_app_icon_resource(menuicons::SIZE).ok()
}
#[cfg(not(windows))]
fn app_menu_icon() -> Option<Image<'static>> {
    None
}

/// The tray menu: the version line, the agents window (which also holds the widget's
/// switches, autostart included), refresh, the widget's own update check and quit, each
/// with an icon.
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let theme = system_theme(app);
    let item = |id: &str, text: &str, icon: menuicons::Icon| {
        IconMenuItem::with_id(app, id, text, true, Some(menu_icon(icon, theme)), None::<&str>)
    };
    let manage = item("manage", "Manage agents…", menuicons::MANAGE)?;
    let refresh = item("refresh", "Refresh now", menuicons::REFRESH)?;
    let check = item("check_update", "Check for updates", menuicons::UPDATE)?;
    let quit = item("quit", "Quit", menuicons::QUIT)?;
    let title = format!("AI Usage {}", selfupdate::VERSION);
    let status = IconMenuItem::with_id(app, "status", &title, false, app_menu_icon(), None::<&str>)?;
    let (sep, sep2, sep3) =
        (PredefinedMenuItem::separator(app)?, PredefinedMenuItem::separator(app)?, PredefinedMenuItem::separator(app)?);
    let menu = Menu::with_items(app, &[&status, &sep, &manage, &refresh, &sep2, &check, &sep3, &quit])?;
    app.manage(SelfUpdate { status, busy: AtomicBool::new(false), next: AtomicI64::new(0) });
    app.manage(TrayIcons(vec![
        (manage, menuicons::MANAGE),
        (refresh, menuicons::REFRESH),
        (check, menuicons::UPDATE),
        (quit, menuicons::QUIT),
    ]));

    let mut tray = TrayIconBuilder::with_id("tray")
        .tooltip(&title)
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(move |app, ev| match ev.id().as_ref() {
            "refresh" => refresh_all(app),
            "manage" => show_admin(app),
            "check_update" => check_self(app, true),
            "quit" => app.exit(0),
            _ => {}
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn main() {
    // On Wayland an app can't place its own window or keep it below the others, and the
    // widget has to do both (its saved position, `alwaysOnBottom`). XWayland can, so run as
    // an X11 client unless the user chose a GDK backend. Before GTK starts, on one thread.
    #[cfg(target_os = "linux")]
    if std::env::var_os("GDK_BACKEND").is_none() {
        std::env::set_var("GDK_BACKEND", "x11");
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show_admin(app)))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            refresh,
            set_agents,
            open_admin,
            get_settings,
            set_setting,
            run_update,
            plan_stage,
            set_stage,
            set_shape,
            get_horizontal,
            start_drag
        ])
        .setup(|app| {
            let cfg_path = app.path().app_config_dir()?.join("config.json");
            let cfg = load_cfg(&cfg_path);
            if let Some(w) = app.get_webview_window("main") {
                keep_frameless(&w);
                if cfg.on_top {
                    apply_on_top(&w, true);
                }
            }
            let mut list = providers::initial();
            providers::apply_agents(&mut list, cfg.agents.as_deref());
            let (tx, rx) = mpsc::channel();
            app.manage(Shared {
                providers: Mutex::new(list),
                wake_tx: tx,
                ui: Mutex::new(Ui::default()),
                cfg: Mutex::new(cfg),
                cfg_path,
                hidden: AtomicBool::new(false),
                save_gen: AtomicU64::new(0),
                saving: AtomicBool::new(false),
            });
            build_tray(app.handle())?;
            let handle = app.handle().clone();
            std::thread::spawn(move || worker(handle, rx));
            Ok(())
        })
        .on_window_event(|window, event| {
            // Only the widget's own position is remembered, not the agents window's.
            match (event, window.label()) {
                (WindowEvent::Moved(p), "main") => on_moved(window.app_handle(), p.x, p.y),
                // The agents window has a fixed dark theme; the widget's follows the system.
                (WindowEvent::ThemeChanged(t), "main") => retheme_tray(window.app_handle(), *t),
                _ => {}
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running AI Usage");
}

#[cfg(test)]
mod tests {
    use super::*;
    use providers::VersionInfo;

    #[test]
    fn bar_keeps_its_place_whichever_way_the_window_extends() {
        // 125% display: a 177×46 bar in a 340×212 window is 221×58 in 425×265 physical px.
        let (bar, stage, sf) = ((177.0, 46.0), (340.0, 212.0), 1.25);
        assert_eq!(bar_in_stage(bar, stage, false, false, sf), ((0, 0), [0, 0, 222, 58]));
        // Above and to the left: the bar is pinned to the window's bottom-right corner, and
        // its rectangle covers the half pixels its edges land on.
        assert_eq!(bar_in_stage(bar, stage, true, true, sf), ((204, 207), [203, 207, 425, 265]));
        assert_eq!(bar_in_stage(bar, stage, false, true, sf), ((0, 207), [0, 207, 222, 265]));
        // No popup to make room for: the window is the bar.
        assert_eq!(bar_in_stage(bar, bar, true, true, 1.0), ((0, 0), [0, 0, 177, 46]));
    }

    #[test]
    fn physical_rect_covers_every_pixel_the_rectangle_touches() {
        assert_eq!(physical_rect([0.0, 54.0, 340.0, 211.0], 1.0), [0, 54, 340, 211]);
        assert_eq!(physical_rect([0.0, 54.0, 340.0, 211.0], 1.25), [0, 67, 425, 264]);
        assert_eq!(physical_rect([10.5, 0.3, 20.5, 9.7], 1.5), [15, 0, 31, 15]);
    }

    #[test]
    fn version_check_error_shown_then_cleared() {
        let mut p = Provider { version: Some("1.5.27".into()), ..Default::default() };
        // `--version` failed too: the known version stays, the check's error is shown.
        apply_version(&mut p, VersionInfo { error: Some("agy release server returned HTTP 404".into()), ..Default::default() });
        assert_eq!(p.version.as_deref(), Some("1.5.27"));
        assert_eq!(p.version_error.as_deref(), Some("agy release server returned HTTP 404"));
        assert!(!p.update_available && p.latest.is_none());
        // The next good check clears it.
        apply_version(&mut p, VersionInfo { current: Some("1.5.27".into()), latest: Some("1.5.28".into()), error: None });
        assert!(p.version_error.is_none() && p.update_available);
        assert_eq!(p.latest.as_deref(), Some("1.5.28"));
        // A failed check after that (offline) keeps the pending update on offer.
        apply_version(&mut p, VersionInfo { error: Some("No connection to registry.npmjs.org; will retry.".into()), ..Default::default() });
        assert!(p.update_available && p.version_error.is_some());
        assert_eq!(p.latest.as_deref(), Some("1.5.28"));
        // Once the update is installed, the kept version is no longer newer.
        apply_version(&mut p, VersionInfo { current: Some("1.5.28".into()), ..Default::default() });
        assert!(!p.update_available);
    }

    #[test]
    fn unreadable_config_kept_aside() {
        let dir = std::env::temp_dir().join(format!("aiusage-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"x": 10, "y": 20, "agents": ["claude"]}"#).unwrap();
        let c = load_cfg(&path);
        assert_eq!((c.x, c.y, c.agents.as_deref()), (Some(10), Some(20), Some(&["claude".to_string()][..])));
        std::fs::write(&path, r#"{"x": 10, "refreshSecs": "fast"}"#).unwrap();
        let c = load_cfg(&path);
        assert!(c.x.is_none());
        let bad = std::fs::read_to_string(dir.join("config.json.bad")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(bad.contains("fast"), "the unreadable file is kept");
    }
}
