# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A Tauri 2 desktop widget (Rust backend, plain HTML/CSS/JS frontend with no bundler) that shows the remaining usage limits of the Claude Code, Codex, Grok and Antigravity (`agy`) CLIs as two rings per icon: the outer ring is the 5-hour limit and the inner ring is the weekly limit. Hovering an icon opens a details popup with an update button. The first target is Windows; macOS and Linux are planned. Keeping memory and CPU use very low is a hard requirement, so don't add frameworks, bundlers or heavy crates.

## Commands

Run Rust commands from `src-tauri/`. In Git Bash, cargo is not on PATH by default, so run `export PATH="$HOME/.cargo/bin:$PATH"` first.

```sh
npx tauri build --no-bundle   # release exe → src-tauri/target/release/aiusage.exe (embeds ui/)
npx tauri build               # NSIS installer
npx tauri dev                 # dev run
cargo clippy --release        # lint (src-tauri/); expected to be warning-free
cargo test --release          # unit tests (in src/util.rs)
cargo test --release iso      # single test by name
```

A plain `cargo build --release` does **not** embed the frontend. Use `npx tauri build`. The exe cannot be overwritten while it is running, so stop `aiusage.exe` before rebuilding.

## Architecture

- **`src-tauri/src/providers.rs`**: one fetcher per harness that returns `Limits { plan, groups: [Group { name, windows: [Win] }] }`.
  - The `Win.kind` value decides where a window is shown. Only `"5h"` and `"weekly"` drive the rings, through `worst()` in `app.js`. Any other kind, such as `"weekly-x"` for per-model limits like Fable, appears only in the popup.
  - Data sources:
    - **Claude:** `GET api.anthropic.com/api/oauth/usage`, called with the token from `~/.claude/.credentials.json` (macOS: Keychain). The response is parsed from the `limits[]` array, falling back to the legacy `five_hour` / `seven_day_*` fields. This endpoint is undocumented, so expect its shape to drift.
    - **Codex:** a short-lived `codex app-server` speaking JSON-RPC over stdio (`initialize` → `initialized` → `account/rateLimits/read`). It takes 2.5–5 s (~0.4–0.55 s CPU, ~58 MB peak). A long-lived app-server was measured (60 MB WS / 26 MB private resident, 0.6 s per warm read) and rejected: with gating it is spawned only ~2×/hour when idle.
    - **agy:** `agy usage --json`. Only the Gemini group is kept on purpose (user preference). Each call boots agy's language server **and the user's MCP servers** (e.g. a Unity MCP in Python, ~2.5 s CPU), and agy has no flag/env to skip them, so it's the most expensive fetch. Every background agy call (`usage`, `--version`) sets `AGY_CLI_DISABLE_AUTO_UPDATE=true` (`AGY_QUIET` in providers.rs; agy compares with exactly `"true"`, `"1"` is ignored): otherwise agy spawns a detached `--bg-updater` that runs `agy --version` with a visible console, flashing an empty Windows Terminal every ~15 min. `agy update` (user-triggered) must not get it.
    - **Grok:** no limits source exists (`limits_supported: false`), so the UI draws one full ring.
  - None of these calls sends prompts to a model, so the widget doesn't consume usage.
  - Version checks use npm dist-tags for Claude and Codex (Claude respects `autoUpdatesChannel` in `~/.claude/settings.json`) and `grok update --check --json` for Grok. agy has no version check. Updates run `<cli> update`.
- **`src-tauri/src/main.rs`**:
  - Shared state, a background `worker` thread that refreshes every `refreshSecs` (default 180, minimum 60) and checks versions every hour, the tray menu, and config persistence (`%APPDATA%\dev.aiusage.widget\config.json`: `x`, `y`, `onTop`, `horizontal`, `refreshSecs`). The tray's "Horizontal layout" item flips `horizontal` and emits an `orientation` event; the page adds `body.horiz` (icons in a row) and re-reports its size.
  - Each provider is fetched on its own scoped thread. After every real change the backend pushes the full provider list to the page as a `snapshot` event (`with_provider` skips the emit when nothing changed).
  - **Activity gating** (`src/gate.rs`): before calling a CLI, the worker compares a cheap activity signature (newest mtime under `~/.codex/sessions`, or agy's `conversations/` + `implicit/` in `~/.gemini/antigravity-cli` and `~/.gemini/antigravity`) with the one at the last good fetch. Unchanged and younger than `max_age` (30 min) → skipped. A window reset (`resets_at` passed), a failed last try, or "Refresh now" (`force`) always fetches. agy also has a 6-min `min_interval`. Claude isn't gated: it's one HTTPS GET, and claude.ai/desktop usage leaves no local trace. The fetches themselves must not write into the watched dirs, or gating never skips.
  - **Idle pause:** with no user input for 10 min (`GetLastInputInfo`, which also covers a locked session) the worker skips cycles and checks every 15 s; the first check after input returns runs a cycle.
  - `find_bin` results are cached and only re-resolved when the cached path stops existing.
  - A failed fetch keeps the previous groups and only sets `error`.
- **`src-tauri/src/util.rs`**: CLI discovery (`find_bin` searches PATH plus each harness's default install directory), process runner with a timeout and no console window, HTTP GET (ureq), and ISO-date and version parsing.
- **`ui/`**: `index.html`, `style.css` and `app.js`, using `window.__TAURI__` (`withGlobalTauri`). Icons are `ui/icons/<provider id>.png` (64×64, transparent).

### Window geometry handshake (spans app.js ↔ main.rs)

The window is exactly as large as the icon bar (`#col`, a column or, with `body.horiz`, a row). When the popup opens, it grows: beside the column, or below/above the row.

1. The page measures `#col` and calls `set_base(w, h)` in logical px. The first call positions the window and shows it. Every call clamps the position into the monitor's work area, so a size change (e.g. switching orientation) can't push it off-screen.
2. On hover, `plan_expand(W, H)` returns `(left, up)`: whether the window must grow to the left / upwards. The page adds `body.left` / `body.up` (`up` is used only in horizontal mode) so the bar stays in the same place on screen.
3. `expand(W, H, left, up)` moves and resizes the window in one Win32 `SetWindowPos` call so it doesn't flicker. `collapse` restores the base size.

The backend stores the position in physical px and the sizes in logical px. `expand` and `collapse` also switch WebView2's memory target between NORMAL and LOW. Window moves caused by expand and collapse are ignored by the position saver (`on_moved`).

Coupled constants: in `style.css`, `#pop { left }` must equal the `#col` width plus `GAP` from `app.js`, and the popup width must match `POP_W`.

## Testing the UI

The window is `alwaysOnBottom`, so it sits under other windows and synthetic hover tests can't reach it. To test hover:

1. Temporarily set `"onTop": true` in the config file and restart the exe.
2. Find the window by enumerating windows of class `"Tauri Window"` that belong to the process. `MainWindowHandle` returns the wrong window.
3. Move the cursor into an icon in small steps. A single `SetCursorPos` jump often doesn't fire `mouseover`.
4. Restore `"onTop": false` afterwards.

The display scale here is 125%, so window rects are physical px = CSS px × 1.25.
