# AI Usage widget

A small desktop widget that shows the remaining usage limits of Claude Code, Codex, Grok and Antigravity (`agy`).
Each icon has two rings: the outer ring is the 5-hour limit and the inner ring is the weekly limit (Grok has a single weekly pool, so it gets one ring).
Hover over an icon to see the details, the reset times and an update button when a newer CLI version is out.

Built with Tauri 2 (Rust and plain HTML/CSS/JS, no bundler).

## Data sources

| Harness | Limits | Version check | Update |
|---|---|---|---|
| Claude Code | `GET api.anthropic.com/api/oauth/usage`, called with the local token from `~/.claude/.credentials.json` (macOS: Keychain) | npm dist-tag (`autoUpdatesChannel`) | `claude update` |
| Codex | `GET chatgpt.com/backend-api/wham/usage`, called with the local token from `~/.codex/auth.json`; falls back to `codex app-server` JSON-RPC `account/rateLimits/read` | npm `@openai/codex` | `codex update` |
| Antigravity | `agy usage --json` | none available | `agy update` |
| Grok | `GET cli-chat-proxy.grok.com/v1/billing?format=credits`, called with the local token from `~/.grok/auth.json` | `grok update --check --json` | `grok update` |

Limits refresh every 3 minutes, or less often for a harness that isn't being used. Version checks run every hour, and both run immediately when you press ⟳ or choose *Refresh now* in the tray menu. Nothing is fetched while the widget is hidden or the computer is idle.

## Build

Requirements: Rust (rustup), Node.js and, on Windows, the MSVC Build Tools.

```sh
npm install
npx tauri dev                  # run in development
npx tauri build --no-bundle    # → src-tauri/target/release/aiusage.exe
npx tauri build                # NSIS installer
```

## Usage

- Drag the `•••` handle to move the widget. Its position is saved.
- The tray menu has *Refresh now*, *Show widget*, *Keep on top*, *Horizontal layout*, *Start with system* and *Quit*.
- Settings are stored in `%APPDATA%\dev.aiusage.widget\config.json` (`refreshSecs`, min 60).
- Provider icons are in `ui/icons/*.png` (64×64, transparent).
