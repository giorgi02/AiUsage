#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod gate;
mod providers;
mod util;

use providers::Provider;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, State, WebviewWindow, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

const VERSION_CHECK_EVERY: Duration = Duration::from_secs(3600);
/// No input for this long (or a locked session): stop polling until the user is back.
const IDLE_PAUSE_SECS: u64 = 10 * 60;
/// How often to look for the user's return while paused (one cheap syscall).
const IDLE_CHECK: Duration = Duration::from_secs(15);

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
}

fn apply_on_top(window: &WebviewWindow, on_top: bool) {
    let _ = window.set_always_on_bottom(!on_top);
    let _ = window.set_always_on_top(on_top);
}

#[derive(Default)]
struct Ui {
    expanded: bool,
    shown: bool,
    /// Collapsed size in logical px, as measured by the page.
    base: (f64, f64),
    /// Collapsed top-left in physical px.
    pos: Option<(i32, i32)>,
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
        .title("AI Usage — Agents")
        .inner_size(400.0, 520.0)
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

/// Moves and resizes in one step so the widget doesn't visibly jump when the popup
/// opens towards the left.
fn set_bounds(window: &WebviewWindow, x: i32, y: i32, w: u32, h: u32) {
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        #[link(name = "user32")]
        extern "system" {
            fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        }
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        unsafe { SetWindowPos(hwnd.0 as isize, 0, x, y, w as i32, h as i32, SWP_NOZORDER | SWP_NOACTIVATE) };
        return;
    }
    let _ = window.set_position(PhysicalPosition::new(x, y));
    let _ = window.set_size(PhysicalSize::new(w, h));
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

/// The page reports its collapsed size; the first call also places and shows the window.
#[tauri::command]
fn set_base(window: WebviewWindow, state: State<Shared>, w: f64, h: f64) {
    let sf = scale(&window);
    let (pos, expanded, first) = {
        let mut ui = state.ui.lock().unwrap();
        ui.base = (w, h);
        if ui.pos.is_none() {
            let saved = {
                let cfg = state.cfg.lock().unwrap();
                cfg.x.zip(cfg.y)
            };
            let saved = saved.filter(|&(x, y)| on_some_monitor(&window, x, y));
            ui.pos = Some(saved.unwrap_or_else(|| default_pos(&window, w, sf)));
        }
        // A new size (e.g. after switching orientation) must not push the widget off-screen.
        let (mut x, mut y) = ui.pos.unwrap();
        if let Some(m) = monitor_at(&window, x, y) {
            let wa = m.work_area();
            x = x.min(wa.position.x + wa.size.width as i32 - px(w, sf) as i32).max(wa.position.x);
            y = y.min(wa.position.y + wa.size.height as i32 - px(h, sf) as i32).max(wa.position.y);
            ui.pos = Some((x, y));
        }
        let first = !ui.shown;
        ui.shown = true;
        (ui.pos.unwrap(), ui.expanded, first)
    };
    if !expanded {
        set_bounds(&window, pos.0, pos.1, px(w, sf), px(h, sf));
    }
    if first {
        let _ = window.show();
        // Until the first hover the widget is only the icon bar: trim from the start.
        set_memory_low(&window, true);
    }
}

/// Which way should a `w`×`h` expansion grow: `(left, up)`. It grows left/up only
/// when there isn't enough room on the right/below.
#[tauri::command]
fn plan_expand(window: WebviewWindow, state: State<Shared>, w: f64, h: f64) -> (bool, bool) {
    let sf = scale(&window);
    let (x, y) = state.ui.lock().unwrap().pos.unwrap_or((0, 0));
    match window.current_monitor().ok().flatten() {
        Some(m) => {
            let wa = m.work_area();
            let left = x + px(w, sf) as i32 > wa.position.x + wa.size.width as i32;
            let up = y + px(h, sf) as i32 > wa.position.y + wa.size.height as i32;
            (left, up)
        }
        None => (false, false),
    }
}

#[tauri::command]
fn expand(window: WebviewWindow, state: State<Shared>, w: f64, h: f64, left: bool, up: bool) {
    let sf = scale(&window);
    let (pos, base) = {
        let mut ui = state.ui.lock().unwrap();
        ui.expanded = true;
        (ui.pos.unwrap_or((0, 0)), ui.base)
    };
    let x = if left { pos.0 + px(base.0, sf) as i32 - px(w, sf) as i32 } else { pos.0 };
    let y = if up { pos.1 + px(base.1, sf) as i32 - px(h, sf) as i32 } else { pos.1 };
    set_bounds(&window, x, y, px(w, sf), px(h, sf));
    set_memory_low(&window, false);
}

#[tauri::command]
fn collapse(window: WebviewWindow, state: State<Shared>) {
    let sf = scale(&window);
    let (pos, base) = {
        let mut ui = state.ui.lock().unwrap();
        ui.expanded = false;
        (ui.pos.unwrap_or((0, 0)), ui.base)
    };
    set_bounds(&window, pos.0, pos.1, px(base.0, sf), px(base.1, sf));
    set_memory_low(&window, true);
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
        // Only user moves count: not our own expand/collapse (a collapse lands back on
        // `pos`), nor the (-32000, -32000) Windows reports for a minimized window.
        if ui.expanded || !ui.shown || ui.pos == Some((x, y)) || x <= -32000 {
            return;
        }
        ui.pos = Some((x, y));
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

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let refresh = MenuItem::with_id(app, "refresh", "Refresh now", true, None::<&str>)?;
    let manage = MenuItem::with_id(app, "manage", "Manage agents…", true, None::<&str>)?;
    let show = CheckMenuItem::with_id(app, "show", "Show widget", true, true, None::<&str>)?;
    let auto_on = app.autolaunch().is_enabled().unwrap_or(false);
    let on_top = app.state::<Shared>().cfg.lock().unwrap().on_top;
    let top = CheckMenuItem::with_id(app, "on_top", "Keep on top", true, on_top, None::<&str>)?;
    let horizontal = app.state::<Shared>().cfg.lock().unwrap().horizontal;
    let horiz = CheckMenuItem::with_id(app, "horizontal", "Horizontal layout", true, horizontal, None::<&str>)?;
    let auto = CheckMenuItem::with_id(app, "autostart", "Start with system", true, auto_on, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&manage, &refresh, &show, &top, &horiz, &auto, &sep, &quit])?;

    let mut tray = TrayIconBuilder::with_id("tray")
        .tooltip("AI Usage")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(move |app, ev| match ev.id().as_ref() {
            "refresh" => refresh_all(app),
            "manage" => show_admin(app),
            "show" => {
                if let Some(w) = app.get_webview_window("main") {
                    let visible = w.is_visible().unwrap_or(true);
                    let _ = if visible { w.hide() } else { w.show() };
                    let _ = show.set_checked(!visible);
                    // The worker rests while the widget is hidden and catches up when it's back.
                    let s = app.state::<Shared>();
                    s.hidden.store(visible, Ordering::Relaxed);
                    if !visible {
                        let _ = s.wake_tx.send(false);
                    }
                }
            }
            "on_top" => {
                let s = app.state::<Shared>();
                let on = {
                    let mut c = s.cfg.lock().unwrap();
                    c.on_top = !c.on_top;
                    c.on_top
                };
                s.save_cfg();
                if let Some(w) = app.get_webview_window("main") {
                    apply_on_top(&w, on);
                }
                let _ = top.set_checked(on);
            }
            "horizontal" => {
                let s = app.state::<Shared>();
                let on = {
                    let mut c = s.cfg.lock().unwrap();
                    c.horizontal = !c.horizontal;
                    c.horizontal
                };
                s.save_cfg();
                // The page re-lays itself out and reports the new size via set_base.
                let _ = app.emit("orientation", on);
                let _ = horiz.set_checked(on);
            }
            "autostart" => {
                let al = app.autolaunch();
                let on = al.is_enabled().unwrap_or(false);
                let _ = if on { al.disable() } else { al.enable() };
                let _ = auto.set_checked(al.is_enabled().unwrap_or(!on));
            }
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
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show_admin(app)))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            refresh,
            set_agents,
            open_admin,
            run_update,
            set_base,
            plan_expand,
            expand,
            collapse,
            get_horizontal,
            start_drag
        ])
        .setup(|app| {
            let cfg_path = app.path().app_config_dir()?.join("config.json");
            let cfg = load_cfg(&cfg_path);
            if cfg.on_top {
                if let Some(w) = app.get_webview_window("main") {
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
            if let (WindowEvent::Moved(p), "main") = (event, window.label()) {
                on_moved(window.app_handle(), p.x, p.y);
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
