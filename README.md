# AI Usage widget

A small desktop widget that shows how much of your usage limits is left in Claude Code, Codex, Antigravity and Grok.

<p align="center">
  <img src="docs/screenshots/demo.gif" alt="Hovering over each agent's icon opens a popup with its limits and reset times" width="395">
</p>

## Reading the rings

<p align="center">
  <img src="docs/screenshots/widget.png" alt="The widget: one icon per agent, each with its limit rings" width="360">
</p>

- The **outer ring** is the 5-hour limit and the **inner ring** is the weekly limit. A full ring means nothing has been used.
- Green means 50% or more is left, orange 20–50%, red less than 20%.
- The white mark shows how much of the period's time is left. A ring that reaches past it will last until the reset.
- A dot on an icon means a newer CLI version is available.

## Details

Hover over an icon to see the exact percentages, the reset times, your plan and the CLI version. From there you can also refresh the numbers (⟳) or update the CLI.

<p align="center">
  <img src="docs/screenshots/popup.png" alt="Popup with Codex's 5-hour and weekly limits and their reset times" width="340">
</p>

## Settings

Drag the `•••` handle to move the widget. The tray icon's menu has *Manage agents…*, *Refresh now*, *Check for updates* and *Quit*.

The first line of that menu shows the widget's version. The widget updates itself: it looks for a new release every few hours, installs it in the background and restarts. Turn off *Update automatically* in *Manage agents…* to stop that; *Check for updates* then installs a new version when you ask for it.

*Manage agents…* opens a window where you choose which agents the widget shows and in what order, and where you can hide the widget, keep it on top, lay it out horizontally, start it with Windows and turn automatic updates on or off.

<p align="center">
  <img src="docs/screenshots/agents.png" alt="Agents window for choosing and ordering the agents the widget shows" width="360">
</p>

## Installation

Download the installer from the [Releases](https://github.com/giorgi02/AiUsage/releases) page and run it. You need Windows 10 or 11 and at least one of the CLIs installed and signed in. The widget uses those sign-ins, so there is nothing else to set up.

Limits refresh every 3 minutes. Checking them never sends a prompt to a model, so it doesn't use them up.

## License

MIT, see [LICENSE](LICENSE).
