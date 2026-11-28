# agentpool-rs

Native desktop AI agent chat client for **ACP v2 (Agent Client Protocol)** built in Rust with **GPUI (`gpui-kit`)** and **Merman** for off-thread Mermaid diagram rendering.

Connect to any compliant ACP v2 agent (`agentpool serve-acp`, `claude-agent-acp`, `codex-acp`, or community agents from the official ACP Registry) over stdio JSON-RPC.

## Features

- **Full ACP v2 Protocol Support** — `initialize`, `auth/login` + `auth/logout` + terminal auth, `session/new`, `session/close`, `session/list` (with directory & archive filters + pagination), `session/resume` (`ReplayFrom::Start`), `session/fork`, `session/archive`/`unarchive`, `session/set_title`, `session/delete`, `session/prompt`, `session/cancel`, `tool_call/cancel`, `terminal/cancel`, `$/cancel_request`, dynamic `session/set_config_option` (`select` + `boolean`), `session/request_permission`, `elicitation/create` (form `Questionnaire` + URL mode), Agent Skills, and MCP-over-ACP (`mcp/message`) stdio tunneling.
- **Multi-Connection & Multi-Session Workspaces** — run multiple live ACP agents side-by-side with isolated working directories, concurrent streaming sessions, per-session drafts & follow-up message queues (steer vs. queue), client-side agent-scoped session pinning, and recursive subagent tree inspection.
- **Rich Native Rendering** — Markdown with `syntect` syntax highlighting, off-thread HiDPI Mermaid diagrams, inline images, collapsible thinking & tool-call cards, unified `Diff` viewer, live ANSI/RGB agent-owned terminal cards (`vt100`), and read-only syntax-highlighted file location viewer.
- **Official ACP Registry & Profiles** — browse, cache, verify (SHA-256), and install agents directly from the ACP Registry or configure custom agent profiles with per-profile default options.
- **Keyboard-First Desktop UX** — `Cmd+K` / `Ctrl+K` Command Palette, cross-platform workspace keymap, Catppuccin Light/Dark/System themes, and atomic JSON persistence (`~/.config/agentpool-rs/{settings,agents}.json`, with automatic read fallback from legacy `chatai/` configs).

## Quick Start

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
