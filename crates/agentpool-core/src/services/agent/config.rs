//! Launch configuration and attachment helpers for ACP v2 agents.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use agent_client_protocol::v2::schema::{
    AudioContent, ContentBlock, EmbeddedResource, EmbeddedResourceResource, ImageContent,
    ResourceLink, TextResourceContents,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

use super::messages::PromptCapabilitiesInfo;

/// Maximum file size (256 KiB) to embed inline as UTF-8 text when the agent
/// supports `embedded_context`. Larger or binary files are sent as `ResourceLink`.
const MAX_EMBEDDED_TEXT_BYTES: usize = 256 * 1024;
/// Maximum size (10 MiB) to base64-encode inline as an `ImageContent` block.
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Maximum size (20 MiB) to base64-encode inline as an `AudioContent` block.
const MAX_AUDIO_BYTES: usize = 20 * 1024 * 1024;

/// Initial launch configuration resolved from CLI arguments and environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpLaunchConfig {
    /// Optional agent command string (e.g. `"agentpool serve-acp"` or `"claude-code-acp"`).
    /// When `Some`, the UI connects automatically on startup.
    pub agent_command: Option<String>,
    /// Working directory passed to ACP v2 `session/new`.
    pub cwd: PathBuf,
}

impl AcpLaunchConfig {
    /// Resolve launch configuration from process CLI args and `ACP_AGENT` env var.
    ///
    /// Supported forms:
    /// - `--agent "<cmd>"` or `-a "<cmd>"`
    /// - `--cwd <dir>`
    /// - `-- <cmd> [args...]`
    /// - `ACP_AGENT="<cmd>"` environment variable (fallback)
    pub fn from_env() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let env_agent = std::env::var("ACP_AGENT").ok();
        let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::parse(&args, env_agent.as_deref(), default_cwd)
    }

    pub fn parse(args: &[String], env_agent: Option<&str>, default_cwd: PathBuf) -> Self {
        let mut agent_command: Option<String> = None;
        let mut cwd = default_cwd;
        let mut i = 0;

        while i < args.len() {
            match args[i].as_str() {
                "--agent" | "-a" => {
                    if let Some(val) = args.get(i + 1) {
                        agent_command = Some(val.clone());
                        i += 2;
                        continue;
                    }
                }
                "--cwd" => {
                    if let Some(val) = args.get(i + 1) {
                        cwd = PathBuf::from(val);
                        i += 2;
                        continue;
                    }
                }
                "--" => {
                    let rest = &args[i + 1..];
                    if !rest.is_empty() {
                        agent_command = Some(shell_join(rest));
                    }
                    break;
                }
                _ => {}
            }
            i += 1;
        }

        if agent_command.is_none() {
            agent_command = env_agent
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }

        Self { agent_command, cwd }
    }
}

fn shell_join(parts: &[String]) -> String {
    parts
        .iter()
        .map(|part| {
            if part.is_empty() || part.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", part.replace('"', "\\\""))
            } else {
                part.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Guess a MIME type from a file extension.
pub fn guess_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("rs") => "text/x-rust",
        Some("py") => "text/x-python",
        Some("js" | "mjs") => "text/javascript",
        Some("ts" | "tsx") => "text/typescript",
        Some("md") => "text/markdown",
        Some("txt") => "text/plain",
        Some("toml") => "application/toml",
        Some("yaml" | "yml") => "application/yaml",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("pdf") => "application/pdf",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("wav") => "audio/wav",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("m4a") => "audio/mp4",
        Some("webm") => "audio/webm",
        _ => "application/octet-stream",
    }
}

/// Convert a local file path into an ACP v2 [`ContentBlock`].
///
/// Honors advertised prompt capabilities:
/// - `caps.image`: base64-encodes image files into `ContentBlock::Image`
/// - `caps.audio`: base64-encodes audio files into `ContentBlock::Audio`
/// - `caps.embedded_context`: embeds small UTF-8 text files into `EmbeddedResource`
/// - fallback: sends a `ResourceLink` (required by all ACP v2 agents)
///
/// Checks file size via `metadata()` before opening the file and reads at most once
/// with a strict upper bound so oversized files are never loaded into memory.
pub fn file_to_content_block(path: &Path, caps: &PromptCapabilitiesInfo) -> ContentBlock {
    let abs_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    file_to_content_block_with(
        &abs_path,
        caps,
        |p| {
            std::fs::metadata(p)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| m.len())
        },
        read_file_bounded,
    )
}

/// Offload [`file_to_content_block`] onto `smol`'s blocking thread pool so file I/O
/// and base64 encoding never stall the async runtime.
#[allow(dead_code)] // Wired by client/mod.rs
pub async fn file_to_content_block_async(
    path: PathBuf,
    caps: PromptCapabilitiesInfo,
) -> ContentBlock {
    smol::unblock(move || file_to_content_block(&path, &caps)).await
}

/// The `file://` URI of a path. A space, `#`, `?`, `%` or a letter such as `ü` is percent-encoded:
/// agents read the URI by its rules, so `Plan #2.md` would be the file `Plan ` for them.
fn file_uri(path: &Path) -> String {
    #[cfg(unix)]
    let path = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(not(unix))]
    let path = {
        let path = path.to_string_lossy().replace('\\', "/");
        // `canonicalize` returns `\\?\C:\dir` and `\\?\UNC\server\share`.
        match path.strip_prefix("//?/UNC/") {
            Some(share) => format!("//{share}"),
            None => format!("/{}", path.strip_prefix("//?/").unwrap_or(&path)),
        }
        .into_bytes()
    };
    let mut uri = String::from(if path.starts_with(b"//") {
        "file:"
    } else {
        "file://"
    });
    for &byte in path.iter() {
        if byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The path of a `file://` URI: the reverse of [`file_uri`]. A `%` that begins no escape stays, as
/// some agents put the path in as it is.
pub(super) fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://").filter(|p| !p.is_empty())?;
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16));
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%'
            && let (Some(high), Some(low)) = (hex(tail.first()), hex(tail.get(1)))
        {
            bytes.push((high * 16 + low) as u8);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    #[cfg(unix)]
    let path = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(bytes);
    #[cfg(not(unix))]
    let path = {
        let path = String::from_utf8_lossy(&bytes).into_owned();
        match path.strip_prefix('/') {
            Some(drive) if drive.as_bytes().get(1) == Some(&b':') => drive.to_string(),
            Some(_) => path,
            // `server/share` of a network drive
            None => format!("//{path}"),
        }
    };
    Some(path.into())
}

fn read_file_bounded(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let cap = (max_bytes as u64).saturating_add(1);
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    file.take(cap).read_to_end(&mut bytes).ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    Some(bytes)
}

fn file_to_content_block_with<M, R>(
    abs_path: &Path,
    caps: &PromptCapabilitiesInfo,
    metadata_len: M,
    read_bytes: R,
) -> ContentBlock
where
    M: FnOnce(&Path) -> Option<u64>,
    R: FnOnce(&Path, usize) -> Option<Vec<u8>>,
{
    let uri = file_uri(abs_path);
    let mime_type = guess_mime_type(abs_path);
    let name = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();

    if let Some(file_len) = metadata_len(abs_path) {
        if caps.image && mime_type.starts_with("image/") {
            if file_len <= MAX_IMAGE_BYTES as u64
                && let Some(bytes) = read_bytes(abs_path, MAX_IMAGE_BYTES)
            {
                return ContentBlock::Image(
                    ImageContent::new(BASE64.encode(bytes), mime_type.to_string()).uri(uri),
                );
            }
        } else if caps.audio && mime_type.starts_with("audio/") {
            if file_len <= MAX_AUDIO_BYTES as u64
                && let Some(bytes) = read_bytes(abs_path, MAX_AUDIO_BYTES)
            {
                return ContentBlock::Audio(AudioContent::new(
                    BASE64.encode(bytes),
                    mime_type.to_string(),
                ));
            }
        } else if caps.embedded_context
            && file_len <= MAX_EMBEDDED_TEXT_BYTES as u64
            && let Some(bytes) = read_bytes(abs_path, MAX_EMBEDDED_TEXT_BYTES)
            && let Ok(text) = String::from_utf8(bytes)
        {
            return ContentBlock::Resource(EmbeddedResource::new(
                EmbeddedResourceResource::TextResourceContents(
                    TextResourceContents::new(text, uri).mime_type(mime_type.to_string()),
                ),
            ));
        }
    }

    ContentBlock::ResourceLink(ResourceLink::new(name, uri).mime_type(mime_type.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_agent_flag_and_cwd() {
        let args: Vec<String> = ["--agent", "agentpool serve-acp", "--cwd", "/tmp/proj"]
            .into_iter()
            .map(String::from)
            .collect();
        let cfg = AcpLaunchConfig::parse(&args, Some("fallback"), PathBuf::from("/default"));
        assert_eq!(cfg.agent_command.as_deref(), Some("agentpool serve-acp"));
        assert_eq!(cfg.cwd, PathBuf::from("/tmp/proj"));
    }

    #[test]
    fn test_parse_double_dash_args() {
        let args: Vec<String> = ["--", "uvx", "agentpool", "serve-acp"]
            .into_iter()
            .map(String::from)
            .collect();
        let cfg = AcpLaunchConfig::parse(&args, None, PathBuf::from("/default"));
        assert_eq!(
            cfg.agent_command.as_deref(),
            Some("uvx agentpool serve-acp")
        );
    }

    #[test]
    fn test_parse_env_fallback() {
        let cfg = AcpLaunchConfig::parse(&[], Some("claude-code-acp"), PathBuf::from("/default"));
        assert_eq!(cfg.agent_command.as_deref(), Some("claude-code-acp"));
        assert_eq!(cfg.cwd, PathBuf::from("/default"));
    }

    #[test]
    fn attached_files_have_a_valid_uri() {
        let root = if cfg!(windows) { "C:/work" } else { "/work" };
        let prefix = if cfg!(windows) {
            "file:///C:/work"
        } else {
            "file:///work"
        };
        for (name, encoded) in [
            ("src/main.rs", "src/main.rs"),
            ("Plan #2.md", "Plan%20%232.md"),
            ("100%25.txt", "100%2525.txt"),
            ("Übersicht.csv", "%C3%9Cbersicht.csv"),
            ("a+b (1)@x.txt", "a+b%20(1)@x.txt"),
        ] {
            let path = Path::new(root).join(name);
            let block = file_to_content_block(&path, &PromptCapabilitiesInfo::default());
            let ContentBlock::ResourceLink(link) = block else {
                panic!("{name}: a link");
            };
            assert_eq!(link.uri, format!("{prefix}/{encoded}"));
            assert_eq!(file_uri_path(&link.uri), Some(path));
        }
        // Not encoded by the agent.
        for name in ["100%.txt", "Übersicht #1.csv"] {
            let path = Path::new(root).join(name);
            assert_eq!(file_uri_path(&format!("{prefix}/{name}")), Some(path));
        }
        assert_eq!(file_uri_path("https://example.com/a"), None);
    }

    #[test]
    fn test_file_to_content_block_encodes_image_audio_and_fallbacks() {
        let dir = std::env::temp_dir().join(format!("chatai-media-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let png_path = dir.join("sample.png");
        let wav_path = dir.join("sample.wav");
        std::fs::write(&png_path, [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(&wav_path, b"RIFF").unwrap();

        let full_caps = PromptCapabilitiesInfo {
            image: true,
            audio: true,
            embedded_context: true,
            skill: false,
        };
        assert!(matches!(
            file_to_content_block(&png_path, &full_caps),
            ContentBlock::Image(img) if img.mime_type.as_ref() == "image/png" && !img.data.is_empty()
        ));
        assert!(matches!(
            file_to_content_block(&wav_path, &full_caps),
            ContentBlock::Audio(aud) if aud.mime_type.as_ref() == "audio/wav" && !aud.data.is_empty()
        ));

        let no_caps = PromptCapabilitiesInfo::default();
        assert!(matches!(
            file_to_content_block(&png_path, &no_caps),
            ContentBlock::ResourceLink(_)
        ));
        assert!(matches!(
            file_to_content_block(&wav_path, &no_caps),
            ContentBlock::ResourceLink(_)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_file_to_content_block_checks_metadata_size_and_never_double_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let full_caps = PromptCapabilitiesInfo {
            image: true,
            audio: true,
            embedded_context: true,
            skill: false,
        };

        // 1. Oversized image, audio, and text files must NEVER invoke the reader
        let cases = [
            (Path::new("/tmp/huge.png"), MAX_IMAGE_BYTES as u64 + 1),
            (Path::new("/tmp/huge.wav"), MAX_AUDIO_BYTES as u64 + 1),
            (
                Path::new("/tmp/huge.txt"),
                MAX_EMBEDDED_TEXT_BYTES as u64 + 1,
            ),
        ];
        for (path, size) in cases {
            let block = file_to_content_block_with(
                path,
                &full_caps,
                |_| Some(size),
                |_, _| panic!("must not read oversized file {}", path.display()),
            );
            assert!(
                matches!(block, ContentBlock::ResourceLink(_)),
                "expected ResourceLink fallback for oversized {}",
                path.display()
            );
        }

        // 2. If reading an image fails (or exceeds bound), it must NOT be read a second time
        //    under embedded_context
        let read_calls = AtomicUsize::new(0);
        let block = file_to_content_block_with(
            Path::new("/tmp/small.png"),
            &full_caps,
            |_| Some(128),
            |_, _| {
                read_calls.fetch_add(1, Ordering::Relaxed);
                None
            },
        );
        assert!(matches!(block, ContentBlock::ResourceLink(_)));
        assert_eq!(read_calls.load(Ordering::Relaxed), 1);

        // 3. End-to-end on real files + async wrapper
        let dir =
            std::env::temp_dir().join(format!("chatai-config-size-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let small_txt = dir.join("small.rs");
        std::fs::write(&small_txt, "fn main() {}\n").unwrap();
        let big_txt = dir.join("big.txt");
        std::fs::write(&big_txt, vec![b'z'; MAX_EMBEDDED_TEXT_BYTES + 1]).unwrap();

        let embedded = smol::block_on(file_to_content_block_async(
            small_txt.clone(),
            full_caps.clone(),
        ));
        assert!(matches!(embedded, ContentBlock::Resource(_)));

        let fallback = smol::block_on(file_to_content_block_async(big_txt.clone(), full_caps));
        assert!(matches!(fallback, ContentBlock::ResourceLink(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
