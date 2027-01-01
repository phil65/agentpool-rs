# agentpool-rs

[![CI](https://github.com/phil65/agentpool-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/phil65/agentpool-rs/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/agentpool-rs.svg)](https://crates.io/crates/agentpool-rs)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Native desktop AI agent chat client for **ACP v2 (Agent Client Protocol)** built in Rust with **Rune (`rune`, `rune-kit`, `rune-theme-opencode`)**.

Connect to any compliant ACP v2 agent (`agentpool serve-acp`, `claude-agent-acp`, `codex-acp`, remote WebSocket/Streamable HTTP servers, or community agents from the official ACP Registry).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/agentpool-rs-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="assets/screenshots/agentpool-rs-light.png" />
  <img alt="agentpool-rs desktop client" src="assets/screenshots/agentpool-rs-dark.png" width="100%" />
</picture>

<details>
<summary>Light &amp; Dark theme previews</summary>

| Dark (Catppuccin Mocha) | Light (Catppuccin Latte) |
| --- | --- |
| ![agentpool-rs Dark](assets/screenshots/agentpool-rs-dark.png) | ![agentpool-rs Light](assets/screenshots/agentpool-rs-light.png) |

</details>

## Features

- **Full ACP v2 Protocol Support (Local & Remote)** — connect over local stdio subprocesses or remote **WebSocket / Streamable HTTP+SSE** (`ws://`, `wss://`, `http://`, `https://` with Bearer auth & custom headers). Supports `initialize`, `auth/login` + `auth/logout` + `auth/status` + terminal auth, `session/new`, `session/close`, `session/list` (with archive filters + pagination), `session/resume` (`ReplayFrom::Start`), `session/fork` (including anchored per-turn cursors), `session/rewind` (`SessionRewound` history truncation), `session/archive`/`unarchive`, `session/set_title`, `session/status`, `session/options`, `session/delete`, `session/prompt` (with `IdempotencyKey` + safe retry, `systemPrompt` `append`/`override`, and verbatim `PromptSuggestionsUpdate` round-tripping), `session/cancel`, `StateUpdate.background` live task strip, inline `ContentBlock::Image` & `ContentBlock::Audio` (with `cpal` PCM WAV playback), `tool_call/cancel`, `terminal/cancel`, `$/cancel_request`, dynamic `session/set_config_option` (`select` + `boolean`), `session/request_permission`, `elicitation/create` (form `Questionnaire` + URL mode), **LLM Providers** (`providers/list`/`set`/`disable`), Agent Skills (`SKILL.md` inspector), and MCP-over-ACP (`mcp/message`) tunneling.
- **Multi-Connection Workspaces & Collapsible Inspector** — run multiple live ACP agents side-by-side in a `SplitView` layout with a collapsible left sidebar (`ByDirectory` / `Flat`, unified across agents with live status and context usage), an optional right-hand inspector (**Activity** branching timeline graph, filterable **ACP Debug Log**, **Project Files** tree, **Git Changes** diff viewer, and syntax-highlighted **File Viewer**), and session turn navigators. Includes per-folder `+` session creation, agent-scoped pinning, per-session drafts & follow-up queues (steer vs. queue), one-click reconnect with auto-resume, and recursive subagent tree inspection.
- **Built-In `agentpool-workspace` MCP Server & Cross-Agent Delegation** — opt-in in-process MCP server (zero-socket **MCP-over-ACP** when supported, with **ephemeral loopback Streamable HTTP** + Bearer auth fallback) exposing `list_connections`, `list_sessions`, `read_session`, `list_agent_profiles`, `open_file_in_viewer`, `open_session_in_split`, and `notify_user`, plus an opt-in **cross-agent delegation** mode (`ask_agent`, `cancel_agent_task`) with a strict depth = 1 recursion guard.
- **Local Tools for Remote Agents (`agentpool-local`)** — ACP v2 has no client file system or terminals, so a remote agent's own tools act on its machine. A per-profile **Local tools** switch (off by default) offers the agent an in-process MCP-over-ACP server with `read_file`, `list_directory`, `write_file`, `edit_file`, and `run_command` on this machine, limited to the connection's working and additional directories (symlinks resolved); writes and commands ask first in the permission overlay (once, or for the rest of the connection), and the agent gets MCP `notifications/progress` while the question is open; a second switch, **Leave approvals to the agent**, drops those prompts for agents you trust. An agent without MCP-over-ACP support gets a notice instead of silently missing the tools.
- **Hooks** — `hooks.json`: a jq filter sees every ACP message in both directions, and what fires runs a command, changes, answers or refuses the message, or cancels the turn. In `agentpool-mcp` a hook can also run a saved program ([docs](https://phil65.github.io/agentpool-rs/hooks/)).
- **In-App Voice Input** — composer microphone button (`Cmd/Ctrl+Shift+R`) backed by `cpal` 16 kHz mono capture, supporting **Whisper API** (OpenAI, Groq, or local `whisper-server` / `speaches` over `/v1/audio/transcriptions`) and **Audio Clip** mode (attaches recorded WAV directly as native ACP v2 `ContentBlock::Audio`).
- **Rich Native Rendering** — virtualized transcript with Markdown, LaTeX math, native vector Mermaid diagrams (`rune-mermaid`), inline Excalidraw drawings (`excalidraw-core`), `shlens` shell command flow explanations, syntax highlighting, in-transcript search (`Cmd/Ctrl+F`), one-click message copy, image **Lightbox** preview (zoom/Save), collapsible thinking & tool-call cards, unified `DiffView`, live ANSI/RGB agent-owned terminal cards (`vt100`), and Markdown/JSON transcript export.
- **Composer Ergonomics** — drag-and-drop file attachments, smart `Cmd/Ctrl+V` clipboard image & file paste, inline `/slash` and per-session `@file` workspace autocomplete, `↑`/`↓` prompt history, clickable Agent Skill chips, prompt suggestion chips, and dynamic session config controls.
- **Official ACP & MCP Registries** — browse, cache, verify (SHA-256), and install ACP agents or configure MCP server presets from the Official MCP Registry (`v0.1`), with off-thread `$PATH` binary/runtime availability badges (`Ready` / `Not on PATH` / `Needs npx`/`uvx`), per-profile default options, and startup auto-connect.
- **Keyboard-First Desktop UX** — `Cmd+K` / `Ctrl+K` Command Palette, cross-platform workspace keymap, responsive sidebar auto-collapse, Light/Dark/System themes, `Compact`/`Default`/`Large` text scale, toggleable desktop OS notifications, and atomic JSON persistence (`~/.config/agentpool-rs/{settings,agents}.json`).

## Quick Start

### Install a release

Archives for Linux (x86_64), macOS (arm64) and Windows (x86_64) are on the
[latest release](https://github.com/phil65/agentpool-rs/releases/latest), for Linux also packages
(releases after 0.10.0; Debian 13, Ubuntu 24.04, Fedora and later):

```bash
sudo apt install ./agentpool-rs_*_amd64.deb      # or: sudo dnf install ./agentpool-rs-*.x86_64.rpm
```

### Install from crates.io

```bash
cargo install agentpool-rs
agentpool-rs --agent "agentpool serve-acp" --cwd /path/to/project
```

### Run from source

```bash
cargo run -- --agent "agentpool serve-acp" --cwd /path/to/project
```

Or launch without arguments to connect via the built-in **Agents Manager** / **ACP Registry**:

```bash
cargo run
```

### Headless Snapshots & Demo Scenes (no live agent or display server required)

```bash
cargo run -- --list-scenes
cargo run -- --snap target/rune-snapshots/full.png --scene full --theme dark
```

### Build & Test

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Documentation

User documentation: <https://phil65.github.io/agentpool-rs/>

- [Architecture & Module Guide](docs/architecture.md)
- [ACP v2 Protocol Coverage Matrix](docs/acp-v2-status.md)
- [Roadmap & Planned Features](docs/roadmap.md)

## License

MIT — see [LICENSE](LICENSE).

## Credits

- Built with [Rune](https://github.com/anomalyco/rune), [agent-client-protocol](https://github.com/agentclientprotocol/rust-sdk), and [shlens](https://crates.io/crates/shlens).
- Icons from [Lucide](https://lucide.dev).
