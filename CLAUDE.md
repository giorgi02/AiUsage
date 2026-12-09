# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A Tauri 2 desktop widget (Rust backend, plain HTML/CSS/JS frontend with no bundler) that shows the remaining usage limits of the Claude Code, Codex, Grok and Antigravity (`agy`) CLIs as two rings per icon: the outer ring is the 5-hour limit and the inner ring is the weekly limit (a provider with only one of the two, like Grok's weekly pool, gets a single ring). Hovering an icon opens a details popup with an update button. The first target is Windows; macOS and Linux are planned. Keeping memory and CPU use very low is a hard requirement, so don't add frameworks, bundlers or heavy crates.

## Commands

Run Rust commands from `src-tauri/`. In Git Bash, cargo is not on PATH by default, so run `export PATH="$HOME/.cargo/bin:$PATH"` first.

```sh
npx tauri build --no-bundle   # release exe → src-tauri/target/release/aiusage.exe (embeds ui/)
npx tauri build               # NSIS installer
npx tauri dev                 # dev run
cargo clippy --release        # lint (src-tauri/); expected to be warning-free
cargo test --release          # unit + offline integration tests (util.rs, gate.rs, providers.rs, main.rs; HTTP ones use a localhost fake server)
cargo test --release iso      # single test by name
cargo test --release live -- --ignored --nocapture   # call every real endpoint and CLI command with this machine's sign-ins; fails on whatever changed
```

Every endpoint has an offline test against a localhost fake server (each fetcher takes its URL: `claude_usage`, `claude_refresh`, `codex_http_at`, `grok_billing`, `npm_dist_tag_at`, `agy_latest_at`), `codex app-server` has one against a fake JSON-RPC peer (`codex_rpc`), and CLI output parsing has tests with recorded output (`agy_limits`, `grok_version_check`, `extract_version`). The live tests (`live_*`) never run `<cli> update` or Claude's real token renewal (it rotates the refresh token). Add both kinds of test when adding a source.

A plain `cargo build --release` does **not** embed the frontend. Use `npx tauri build`. The exe cannot be overwritten while it is running, so stop `aiusage.exe` before rebuilding.

## Architecture

- **`src-tauri/src/providers.rs`**: one fetcher per harness that returns `Limits { plan, groups: [Group { name, windows: [Win] }] }`.
  - The `Win.kind` value decides where a window is shown. Only `"5h"` and `"weekly"` drive the rings, through `worst()` in `app.js`. Any other kind, such as `"weekly-x"` for per-model limits like Fable, appears only in the popup.
  - Data sources:
    - **Claude:** `GET api.anthropic.com/api/oauth/usage`, called with the token from `.credentials.json` in Claude Code's config dir (`util::claude_home`: `CLAUDE_CONFIG_DIR`, else `~/.claude`; macOS: Keychain). A 200 response with no known windows is an error, not an empty success. The response is parsed from the `limits[]` array, falling back to the legacy `five_hour` / `seven_day_*` fields. This endpoint is undocumented, so expect its shape to drift. The token lasts ~8 h and Claude Code only renews it while it's used, so an expired one is renewed by the widget itself (`claude_refresh`) exactly as Claude Code does it: `POST platform.claude.com/v1/oauth/token` with Claude Code's client id, holding Claude Code's refresh locks (mkdir locks `~/.claude/.oauth_refresh.lock` and `~/.claude.lock`), re-reading the file under the lock, and saving only if the file still holds the refresh token that was sent. Refresh tokens rotate, so breaking any of these rules can sign Claude Code out. The Keychain (macOS) is never written; there the old "open Claude Code" error stays.
    - **Codex:** `GET chatgpt.com/backend-api/wham/usage` (the endpoint Codex itself reads), called with `tokens.access_token` and `tokens.account_id` from `$CODEX_HOME/auth.json`: ~0.5 s, no process. Undocumented. Anything it can't answer (no ChatGPT sign-in, token rejected, unknown shape) falls back to a short-lived `codex app-server` speaking JSON-RPC over stdio (`initialize` → `initialized` → `account/rateLimits/read`), which takes 2.5–5 s (~0.4–0.55 s CPU, ~58 MB peak) but also renews the token. A network error does not fall back. The two sources name their fields differently (`CodexShape`).
    - **agy:** `agy usage --json`. Only the Gemini group is kept on purpose (user preference). Each call boots agy's language server **and the user's MCP servers** (e.g. a Unity MCP in Python, ~2.5 s CPU), and agy has no flag/env to skip them, so it's the most expensive fetch. Every background agy call (`usage`, `--version`) sets `AGY_CLI_DISABLE_AUTO_UPDATE=true` (`AGY_QUIET` in providers.rs; agy compares with exactly `"true"`, `"1"` is ignored): otherwise agy spawns a detached `--bg-updater` that runs `agy --version` with a visible console, flashing an empty Windows Terminal every ~15 min. `agy update` (user-triggered) must not get it.
    - **Grok:** `GET cli-chat-proxy.grok.com/v1/billing?format=credits` with the OIDC token from `~/.grok/auth.json` and the header `X-XAI-Token-Auth: xai-grok-cli` (what Grok's own `/usage` panel reads; undocumented). It reports one usage pool per period (`creditUsagePercent`, weekly on SuperGrok, shared with grok.com), which becomes a single `"weekly"` window. The token lasts ~6 h and only the CLI may renew it, so an expired one triggers one `grok models` call first. `grok usage --json` is the documented source but needs Grok's background service, which doesn't run on Windows yet ("can't show your plan's usage here yet"); switch to it once it works.
    - A provider without any source would set `limits_supported: false` (`has_limits`), and the UI then draws one full ring.
  - None of these calls sends prompts to a model, so the widget doesn't consume usage.
  - Version checks use npm dist-tags for Claude and Codex (Claude respects `autoUpdatesChannel` in `~/.claude/settings.json`), `grok update --check --json` for Grok, and for agy the release manifest its own auto-updater reads (`AGY_UPDATE_BASE/manifests/<GOOS>_<GOARCH>.json` → `version`; undocumented, found in agy.exe; `live_agy_release_server` checks agy.exe still uses it). A failed check sets `versionError`, shown in the popup, keeps the last known `latest` (so a pending update stays offered) and is retried after 10 min instead of an hour (`Gate::version_due`). Updates run `<cli> update`.
  - A cheaper agy limits source was looked into and rejected: agy keeps a ~1 h Google token in Windows Credential Manager (`gemini:antigravity`) and the language server calls `cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary`, but a direct call with that token (with or without `project` from `cache/default_project_id.txt`) gets 403 `SUBSCRIPTION_REQUIRED`.
- **`src-tauri/src/main.rs`**:
  - Shared state, a background `worker` thread that refreshes every `refreshSecs` (default 180, minimum 60) and checks versions every hour, the tray menu, and config persistence (`%APPDATA%\dev.aiusage.widget\config.json`: `x`, `y`, `onTop`, `horizontal`, `refreshSecs`, `agents`). The tray's "Horizontal layout" item flips `horizontal` and emits an `orientation` event; the page adds `body.horiz` (icons in a row) and re-reports its size.
  - The config is saved via a temp file + rename; one that can't be parsed is copied to `config.json.bad` before the defaults replace it.
  - **Agent selection:** `agents` in the config is the ordered list of ids the widget shows. Missing means it was never set: every installed agent is shown, in the default order, including one installed later. `providers::apply_agents` sets `Provider.enabled` and sorts the list (picked agents first, in order), so the snapshot order is the display order. The page shows `enabled && installed` agents, or a "+" tile that opens the agents window when there are none. An agent that isn't picked is never fetched (no limits or version call). The cycle clears its numbers and resets its gate, so adding it back fetches it at once. Fetch results apply the auto-pick (`show_if_auto`) by reading the config while the provider list is locked, so a pick saved mid-fetch is never undone (lock order: `providers` → `cfg`, never the reverse). `set_agents` wakes the worker only when an agent was added; reordering or removing must not trigger fetches.
  - **Agents window** (`ui/admin.html|css|js`, label `admin`): add, remove and reorder agents (drag the grip or use ↑/↓). Each change calls `set_agents`, which sanitizes the ids, saves them, emits a `snapshot`, wakes the worker and returns the new list. Opened from the tray ("Manage agents…"), a second launch of the exe (single-instance callback) or the widget's "+". It is built on demand by `show_admin` and destroyed when closed. It copies the main window's `additionalBrowserArgs`, because WebView2 windows sharing a profile need the same ones. `open_admin` must stay `async`: building a window from a sync command deadlocks on Windows. Only the `main` window's moves are saved as the widget position.
  - Each provider is fetched on its own scoped thread. After every real change the backend pushes the full provider list to the page as a `snapshot` event (`with_provider` skips the emit when nothing changed).
  - **Activity gating** (`src/gate.rs`): before fetching, the worker compares a cheap activity signature (newest mtime under the harness's session data plus its sign-in file: `~/.codex/sessions` + `auth.json`, `~/.grok/sessions` + `auth.json`, agy's `conversations/` + `implicit/` in `~/.gemini/antigravity-cli` and `~/.gemini/antigravity`) with the one at the last good fetch. Unchanged and younger than `max_age` (agy 30 min; Codex and Grok 15 min) → skipped, and such a provider doesn't even get a thread that cycle. A window reset (`resets_at` passed) or "Refresh now" (`force`) always fetches. agy also has a 6-min `min_interval`. Claude isn't gated: it's one HTTPS GET, and claude.ai/desktop usage leaves no local trace. The fetches themselves must not write into the watched paths, or gating never skips.
  - **Failure backoff:** a failed fetch is retried on the next cycle, then after 2, 4, 8 and at most 15 min while it keeps failing (signed out, HTTP 429, offline). A changed activity signature (e.g. a new sign-in rewrote the credentials file) or "Refresh now" retries at once.
  - **Idle pause:** with no user input for 10 min (`GetLastInputInfo`, which also covers a locked session) the worker skips cycles and checks every 15 s; the first check after input returns runs a cycle. While the widget is hidden from the tray the worker blocks on its channel and fetches nothing; showing it again runs a (gated) cycle.
  - `find_bin` results are cached and only re-resolved when the cached path stops existing.
  - A failed fetch keeps the previous groups and only sets `error`.
  - "Refresh now" (tray or popup) marks the shown agents `loading`; the popup's ⟳ spins until their fetch ends. A provider that has an error and a window whose reset has passed is drawn dimmed, because its "full" ring is a guess.
- **`src-tauri/src/util.rs`**: CLI discovery (`find_bin` searches PATH plus each harness's default install directory), process runner with a timeout and no console window (a timeout kills the whole process tree via `kill_tree`; after the process exits, its output pipes get at most 2 s to close, since a process it left behind can hold them open forever), HTTP GET (ureq), and ISO-date and version parsing.
- **`ui/`**: `index.html`, `style.css` and `app.js` (widget), `admin.*` (agents window), using `window.__TAURI__` (`withGlobalTauri`). Icons are `ui/icons/<provider id>.png` (64×64, transparent).

### Window geometry handshake (spans app.js ↔ main.rs)

The window is exactly as large as the icon bar (`#col`, a column or, with `body.horiz`, a row). When the popup opens, it grows: beside the column, or below/above the row.

1. The page measures `#col` and calls `set_base(w, h)` in logical px. The first call positions the window and shows it. Every call clamps the position into the monitor's work area, so a size change (e.g. switching orientation) can't push it off-screen.
2. On hover, and again whenever the popup's size changes, `plan_expand(W, H)` returns `(left, up)`: whether the window must grow to the left / upwards to stay inside the work area. The page adds `body.left` / `body.up` so the bar stays in the same place on screen (in vertical mode `up` only happens when the popup is taller than the bar).
3. `expand(W, H, left, up)` moves and resizes the window in one Win32 `SetWindowPos` call so it doesn't flicker. `collapse` restores the base size.

In `app.js` all of this goes through `sync()`, which runs one pass at a time (`grow()` or `shrink()`) and repeats while the hover state changed underneath it. Don't call `plan_expand` / `expand` / `collapse` from anywhere else: overlapping calls let a stale measurement resize the window last.

The backend stores the position in physical px and the sizes in logical px. The WebView2 memory target is LOW from the first show and while collapsed, NORMAL while expanded. Window moves caused by expand and collapse are ignored by the position saver (`on_moved`), which writes the config once the window has rested for 800 ms and only if the position really changed.

Coupled constants: in `style.css`, `#pop { left }` must equal the `#col` width plus `GAP` from `app.js`, and the popup width must match `POP_W`.

## Testing the UI

The page can be driven without the real mouse: start the exe with `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9333`, connect to the page target listed at `http://127.0.0.1:9333/json` and use `Input.dispatchMouseEvent` / `Runtime.evaluate` (top-level names such as `showPop`, `hidePop`, `expanded` are reachable). The virtual cursor is pinned to client coordinates, so when the window grows left/up re-aim it at the icon, or the page sees a `mouseleave`. Only one instance can run, so stop the installed widget first.

The window is `alwaysOnBottom`, so it sits under other windows and OS-level synthetic hover tests can't reach it. To test hover with the real cursor:

1. Temporarily set `"onTop": true` in the config file and restart the exe.
2. Find the window by enumerating windows of class `"Tauri Window"` that belong to the process. `MainWindowHandle` returns the wrong window.
3. Move the cursor into an icon in small steps. A single `SetCursorPos` jump often doesn't fire `mouseover`.
4. Restore `"onTop": false` afterwards.

The display scale here is 125%, so window rects are physical px = CSS px × 1.25.
