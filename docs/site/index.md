# agentpool-rs

A native desktop chat client for agents that speak **ACP v2** (Agent Client Protocol): local
commands such as `agentpool serve-acp`, `claude-agent-acp` or `codex-acp`, agents from the ACP
Registry, and remote servers over WebSocket or HTTP. Written in Rust, for Linux, macOS and Windows.

![The workspace: sessions on the left, a transcript with code, diff and terminal](https://raw.githubusercontent.com/phil65/agentpool-rs/main/assets/screenshots/agentpool-rs-dark.png#only-dark)
![The workspace: sessions on the left, a transcript with code, diff and terminal](https://raw.githubusercontent.com/phil65/agentpool-rs/main/assets/screenshots/agentpool-rs-light.png#only-light)

## Install

=== "Binary"

    Download the archive for Linux (x86_64), macOS (arm64) or Windows (x86_64) from the
    [latest release](https://github.com/phil65/agentpool-rs/releases/latest).

=== "Cargo"

    ```bash
    cargo install agentpool-rs
    ```

    On Linux this needs a few development packages (ALSA, fontconfig, Vulkan, Wayland, X11); the
    list is in the [CI workflow](https://github.com/phil65/agentpool-rs/blob/main/.github/workflows/ci.yml).

=== "Latest from git"

    ```bash
    cargo install --git https://github.com/phil65/agentpool-rs agentpool-rs
    ```

!!! note

    These pages describe the current `main` branch. Release 0.2.0 doesn't have all of it yet: voice
    input, the [tools for agents](tools.md) and some shortcuts are newer.

## Start

```bash
agentpool-rs --agent "agentpool serve-acp" --cwd /path/to/project
```

Without `--agent` the app connects to your default agent, or lets you
[pick one](agents.md). To render any built-in sample scene headlessly without an agent or display
server:

```bash
agentpool-rs --list-scenes
agentpool-rs --snap full.png --scene full --theme dark
```

## What it does

- **Several agents and sessions at once**, side by side in panes, grouped by folder in the sidebar.
  Subagents appear as a tree below their session.
- **Full transcripts**: Markdown with highlighted code, LaTeX math, native Mermaid diagrams,
  inline Excalidraw drawings, shell command flow explanations, images, diffs, live terminals,
  search, and export to Markdown or JSON.
- **Questions from the agent** in the app: permissions, forms, sign-in.
- **Follow-ups while the agent works**: queue a message, or steer with it now.
- **[Tools for agents](tools.md)**: let agents see your workspace, ask each other, or work on this
  machine's files from a remote server.
- **Voice input** with the system's dictation, a Whisper API, or as an audio clip.

[ACP v2 coverage](acp-coverage.md) lists every protocol method.
