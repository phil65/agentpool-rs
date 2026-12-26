# Settings

The app writes two JSON files; you can change everything in them from the app.

| System | Folder |
|---|---|
| Linux | `$XDG_CONFIG_HOME/agentpool-rs`, else `~/.config/agentpool-rs` |
| macOS | `~/Library/Application Support/agentpool-rs` |
| Windows | `%APPDATA%\agentpool-rs` |

- `agents.json`: your [agents](agents.md) and which one is the default.
- `settings.json`: theme, text size, layout, folders, system prompt, MCP server presets, voice input.

A file that cannot be loaded (for example after a typo) is kept as `agents.json.invalid` or
`settings.json.invalid` before the app continues with the defaults; the log names the reason. To get
it back, quit the app, correct that copy and rename it to the original name. A file that cannot be
read at all (for example because of its permissions) stays where it is until the app saves something,
and only then gets such a name.

Secret values (remote bearer tokens, secret agent/MCP environment variables and headers, and the
speech-to-text API key) are stored in the platform keyring (macOS Keychain, Windows Credential
Manager, or Linux Secret Service) rather than in plain text; the JSON files keep only references,
falling back to plain text only when no system keyring is available. On Linux and macOS only you can
read the two files. If one of them is a symlink, for example into a dotfiles folder, the app writes to
the file it points to.

## Voice input

| Backend | |
|---|---|
| System | the dictation of macOS or Windows |
| Whisper API | an OpenAI-compatible `/v1/audio/transcriptions` address: OpenAI, Groq, or a local `whisper-server` / `speaches` |
| Audio clip | no transcription: the recording is sent to the agent |

Without a key in the settings the app uses `OPENAI_API_KEY` for openai.com and `GROQ_API_KEY` for groq.com.
