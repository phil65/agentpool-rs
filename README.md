# agentpool-rs

[![CI](https://github.com/phil65/agentpool-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/phil65/agentpool-rs/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/agentpool-rs.svg)](https://crates.io/crates/agentpool-rs)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Native desktop AI agent chat client for **ACP v2 (Agent Client Protocol)** built in Rust with **GPUI (`gpui-kit`)** and **Merman** for off-thread Mermaid diagram rendering.

Connect to any compliant ACP v2 agent (`agentpool serve-acp`, `claude-agent-acp`, `codex-acp`, or community agents from the official ACP Registry) over stdio JSON-RPC.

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

- **Full ACP v2 Protocol Support** — `initialize`, `auth/login` + `auth/logout` + `auth/status` + terminal auth, `session/new`, `session/close`, `session/list` (with archive filters + pagination), `session/resume` (`ReplayFrom::Start`), `session/fork`, `session/archive`/`unarchive`, `session/set_title`, `session/status`, `session/options`, `session/delete`, `session/prompt`, `session/cancel`, `tool_call/cancel`, `terminal/cancel`, `$/cancel_request`, dynamic `session/set_config_option` (`select` + `boolean`), `session/request_permission`, `elicitation/create` (form `Questionnaire` + URL mode), **LLM Providers** (`providers/list`/`set`/`disable`), Agent Skills, and MCP-over-ACP (`mcp/message`) stdio tunneling.
- **Multi-Connection & Multi-Project Workspaces** — run multiple live ACP agents side-by-side with concurrent streaming sessions, collapsible **directory-grouped sessions** (`ByDirectory` / `Flat`) with per-folder `+` session creation and `additional_directories` badges, live sidebar session search, agent-scoped pinning, per-session drafts & follow-up queues (steer vs. queue), one-click reconnect with auto-resume, and recursive subagent tree inspection.
- **Rich Native Rendering** — Markdown with `syntect` syntax highlighting, in-transcript search (`Cmd/Ctrl+F`), one-click message copy, off-thread HiDPI Mermaid diagrams and inline images with full-size **Lightbox** preview (Copy/Save), collapsible thinking & tool-call cards, unified `Diff` viewer, live ANSI/RGB agent-owned terminal cards (`vt100`), read-only syntax-highlighted file viewer, and Markdown/JSON transcript export.
- **Composer Ergonomics** — drag-and-drop file attachments, smart `Cmd/Ctrl+V` clipboard image & file paste, inline `/slash` and per-session `@file` workspace autocomplete, `↑`/`↓` prompt history, Agent Skill chips, prompt suggestion chips, and dynamic session config controls.
- **Official ACP Registry & Profiles** — browse, cache, verify (SHA-256), and install agents directly from the ACP Registry or configure custom profiles with off-thread `$PATH` binary/runtime availability badges (`Ready` / `Not on PATH` / `Needs npx`/`uvx`), per-profile default options, and startup auto-connect.
- **Keyboard-First Desktop UX** — `Cmd+K` / `Ctrl+K` Command Palette, cross-platform workspace keymap, responsive sidebar auto-collapse, Catppuccin Light/Dark/System themes, `Compact`/`Default`/`Large` text scale, remembered window size, toggleable desktop OS notifications, and atomic JSON persistence (`~/.config/agentpool-rs/{settings,agents}.json`).

## Quick Start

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

### Seeded Demo Mode (no live agent required)

```bash
cargo run -- --demo=full --theme=dark
# Available scenes: full | overlays | subagent | palette | agents | setup | settings | disconnected
```

### Build & Test

```bash
cargo clippy --all-targets -- -D warnings
cargo test
```

## Documentation

- [Architecture & Module Guide](docs/architecture.md)
- [ACP v2 Protocol Coverage Matrix](docs/acp-v2-status.md)
- [Roadmap & Planned Features](docs/roadmap.md)

## License

MIT — see [LICENSE](LICENSE).

## Credits

- Built with [gpui-kit](https://github.com/longbridge/gpui-kit), [agent-client-protocol](https://github.com/agentclientprotocol/rust-sdk), and [merman](https://github.com/Latias94/merman).
- Icons from [Lucide](https://lucide.dev).
