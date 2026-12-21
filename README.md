# AI Usage widget

A small desktop widget for Windows and Linux that shows how much is left of your usage limits in Claude Code, Codex, Antigravity and Grok.

<p align="center">
  <img src="docs/screenshots/widget.png" alt="The widget: one icon per agent, each with its limit rings" width="360">
</p>

## Reading the rings

- The **outer ring** is the 5-hour limit and the **inner ring** is the weekly limit. A full ring means nothing has been used. An agent with only one limit, like Grok, has a single ring.
- Green means 50% or more is left, orange 20–50%, red less than 20%.
- The white mark shows how much of the period's time is left. A ring that reaches past it will last until the reset.
- A dot on an icon means a newer CLI version is available.

## Details

Hover over an icon to see the exact percentages, the reset times, your plan and the CLI version. From there you can also refresh the numbers (⟳) or update the CLI.

<p align="center">
  <img src="docs/screenshots/demo.gif" alt="Hovering over each agent's icon opens a popup with its limits and reset times" width="395">
</p>

## Settings

Drag the `•••` handle to move the widget. The tray icon's menu shows the widget's version and has *Manage agents…*, *Refresh now*, *Check for updates* and *Quit*.

*Manage agents…* opens a window where you choose which agents the widget shows and in what order. Under *Widget settings* in the same window you can hide the widget, keep it on top, lay it out in a row or a column, start it when you sign in and turn automatic updates on or off.

<p align="center">
  <img src="docs/screenshots/agents.png" alt="Agents window for choosing and ordering the agents the widget shows" width="360">
</p>

The widget updates itself: every few hours it looks for a new release, installs it in the background and restarts. With *Update automatically* turned off, it installs a new version only when you choose *Check for updates*.

## Installation

Download it from the [Releases](https://github.com/giorgi02/AiUsage/releases) page:

- **Windows 10 or 11:** run `AiUsage_<version>_x64-setup.exe`.
- **Linux (x86-64):** make `AiUsage_<version>_amd64.AppImage` executable (`chmod +x`) and run it, or on Debian and Ubuntu install the `.deb` (`sudo apt install ./AiUsage_<version>_amd64.deb`). The AppImage updates itself; a `.deb` install only tells you when a new version is out. On GNOME the tray icon needs the AppIndicator extension. Under Wayland the widget runs through XWayland, which lets it keep its place on the desktop.

You need at least one of the CLIs installed and signed in. The widget uses those sign-ins, so there is nothing else to set up.

Limits refresh every 3 minutes. Checking them never sends a prompt to a model, so it doesn't use them up.

## License

MIT, see [LICENSE](LICENSE).
