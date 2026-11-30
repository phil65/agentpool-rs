//! Voice input support built on [`gpui_kit::component::speech`].
//!
//! Provides:
//! - Pure PCM16 WAV encoding (`encode_wav_pcm16`) for 16 kHz mono mic captures.
//! - [`OpenAiSpeechRecognizer`]: a [`SpeechRecognizer`] that sends recorded WAV audio
//!   to any OpenAI-compatible `/v1/audio/transcriptions` endpoint (OpenAI, Groq Whisper,
//!   or local `whisper-server` / `speaches`) with zero C/C++ build dependencies.
//! - [`AudioClipRecognizer`]: a [`SpeechRecognizer`] that saves the recorded WAV to a
//!   temporary file and attaches it to the active prompt so multimodal ACP v2 agents
//!   receive native `ContentBlock::Audio`.
//! - [`build_speech_state`]: constructs a configured [`SpeechState`] from [`SpeechSettings`].

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use gpui_kit::{
    App, Context, Task,
    component::speech::{
        AudioFormat, RecognitionSession, SpeechError, SpeechRecognizer, SpeechSink, SpeechState,
    },
};

use crate::settings::{SpeechBackend, SpeechSettings};

/// Default PCM sample rate for voice capture (16 kHz, standard for Whisper & speech APIs).
pub const SPEECH_SAMPLE_RATE: u32 = 16_000;
/// Default channel count for voice capture (mono).
pub const SPEECH_CHANNELS: u16 = 1;
/// Hard cap on a single recording (5 minutes @ 16 kHz mono ≈ 9.6 MiB PCM / WAV).
const MAX_RECORDING_SAMPLES: usize = (SPEECH_SAMPLE_RATE as usize) * 60 * 5;
/// Maximum HTTP response body accepted from an STT endpoint (2 MiB).
const MAX_TRANSCRIPTION_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

static NEXT_VOICE_CLIP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Temporary directory where recorded voice clips are stored before prompt dispatch.
pub fn voice_clip_temp_dir() -> PathBuf {
    std::env::temp_dir().join("agentpool-rs-voice")
}

/// Encode signed 16-bit PCM samples as a standard RIFF/WAVE (`audio/wav`) file.
pub fn encode_wav_pcm16(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let block_align: u16 = channels.saturating_mul(bits_per_sample / 8);
    let byte_rate: u32 = sample_rate.saturating_mul(u32::from(block_align));
    let data_bytes: u32 = (samples.len().saturating_mul(2)).min(u32::MAX as usize) as u32;
    let riff_size: u32 = 36u32.saturating_add(data_bytes);

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (PCM)
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Write encoded WAV bytes atomically to a unique temporary file under `dir`.
pub fn save_voice_clip_wav(dir: &Path, wav_bytes: &[u8]) -> Result<PathBuf> {
    let seq = NEXT_VOICE_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = dir.join(format!("voice-{pid}-{seq}.wav"));
    crate::persistence::write_atomic(&path, wav_bytes)?;
    Ok(path)
}

/// Whether `endpoint_url` targets a loopback/local host where an API key is normally optional.
pub fn is_local_endpoint(endpoint_url: &str) -> bool {
    let lower = endpoint_url.trim().to_ascii_lowercase();
    let host_port = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .unwrap_or(&lower)
        .split('/')
        .next()
        .unwrap_or("");
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
}

/// Resolve the bearer token to send to an OpenAI-compatible STT endpoint.
///
/// Precedence:
/// 1. Explicit `settings.api_key` if non-empty
/// 2. `GROQ_API_KEY` when targeting `groq.com`
/// 3. `OPENAI_API_KEY` when targeting `openai.com`
pub fn resolve_stt_api_key(settings: &SpeechSettings) -> Option<String> {
    if let Some(key) = settings.api_key.as_deref().map(str::trim)
        && !key.is_empty()
    {
        return Some(key.to_string());
    }
    let lower = settings.endpoint_url.to_ascii_lowercase();
    if lower.contains("groq.com") {
        std::env::var("GROQ_API_KEY")
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
    } else if lower.contains("openai.com") {
        std::env::var("OPENAI_API_KEY")
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
    } else {
        None
    }
}

/// Build a `multipart/form-data` body for an OpenAI-compatible `/v1/audio/transcriptions` POST.
pub fn build_multipart_transcription_body(
    boundary: &str,
    wav_bytes: &[u8],
    model: &str,
    language: Option<&str>,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + 512);

    // file field
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(b"\r\n");

    // model field
    let model = model.trim();
    if !model.is_empty() {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
        body.extend_from_slice(model.as_bytes());
        body.extend_from_slice(b"\r\n");
    }

    // response_format field
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"response_format\"\r\n\r\n");
    body.extend_from_slice(b"json\r\n");

    // optional language hint
    if let Some(lang) = language.map(str::trim).filter(|l| !l.is_empty()) {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"language\"\r\n\r\n");
        body.extend_from_slice(lang.as_bytes());
        body.extend_from_slice(b"\r\n");
    }

    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// Extract transcript text from an OpenAI-compatible JSON (`{"text": "..."}`) or plain-text reply.
pub fn parse_transcription_response(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(text) = value.get("text").and_then(|v| v.as_str())
    {
        return text.trim().to_string();
    }
    trimmed.to_string()
}

/// POST a WAV payload to an OpenAI-compatible transcription endpoint and return the transcript.
pub fn transcribe_openai_compatible(settings: &SpeechSettings, wav_bytes: &[u8]) -> Result<String> {
    let url = settings.endpoint_url.trim();
    if url.is_empty() {
        bail!("Speech endpoint URL is empty. Configure it in Settings.");
    }
    let api_key = resolve_stt_api_key(settings);
    if api_key.is_none() && !is_local_endpoint(url) {
        let lower = url.to_ascii_lowercase();
        if lower.contains("groq.com") {
            bail!("Missing Groq API key. Add one in Settings or export GROQ_API_KEY.");
        } else if lower.contains("openai.com") {
            bail!("Missing OpenAI API key. Add one in Settings or export OPENAI_API_KEY.");
        }
    }

    let boundary = format!(
        "----agentpool-rs-stt-{}-{}",
        std::process::id(),
        NEXT_VOICE_CLIP_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let body = build_multipart_transcription_body(
        &boundary,
        wav_bytes,
        &settings.model,
        settings.language.as_deref(),
    );

    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut req = agent
        .post(url)
        .header(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        )
        .header("Accept", "application/json");
    if let Some(key) = api_key {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }

    let mut response = req
        .send(body)
        .with_context(|| format!("Failed to reach speech endpoint `{url}`"))?;
    let status = response.status().as_u16();
    let resp_bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_TRANSCRIPTION_RESPONSE_BYTES)
        .read_to_vec()
        .context("Failed to read speech transcription response body")?;
    let resp_text = String::from_utf8_lossy(&resp_bytes);

    if !(200..300).contains(&status) {
        let detail = serde_json::from_str::<serde_json::Value>(&resp_text)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message").or(Some(e)))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| resp_text.trim().chars().take(200).collect());
        if detail.is_empty() {
            bail!("Speech endpoint returned HTTP {status}");
        }
        bail!("Speech endpoint HTTP {status}: {detail}");
    }

    Ok(parse_transcription_response(&resp_text))
}

/// Merge a live or final voice transcript onto the composer text captured before dictation started.
pub fn merge_dictation_text(prefix: &str, transcript: &str) -> String {
    let spoken = transcript.trim();
    if spoken.is_empty() {
        return prefix.to_string();
    }
    if prefix.is_empty() {
        return spoken.to_string();
    }
    if prefix.ends_with(char::is_whitespace) {
        format!("{prefix}{spoken}")
    } else {
        format!("{prefix} {spoken}")
    }
}

/// OpenAI-compatible HTTP [`SpeechRecognizer`] (OpenAI, Groq Whisper, or local `whisper-server`).
#[derive(Clone)]
pub struct OpenAiSpeechRecognizer {
    settings: SpeechSettings,
}

impl OpenAiSpeechRecognizer {
    pub fn new(settings: SpeechSettings) -> Self {
        Self { settings }
    }
}

struct OpenAiRecognitionSession {
    settings: SpeechSettings,
    sink: SpeechSink,
    samples: Vec<i16>,
    pending_task: Option<Task<()>>,
}

impl SpeechRecognizer for OpenAiSpeechRecognizer {
    fn audio_format(&self) -> AudioFormat {
        AudioFormat::new(SPEECH_SAMPLE_RATE, SPEECH_CHANNELS)
    }

    fn is_available(&self, _cx: &App) -> bool {
        !self.settings.endpoint_url.trim().is_empty()
    }

    fn start(
        &self,
        sink: SpeechSink,
        cx: &mut App,
    ) -> std::result::Result<Box<dyn RecognitionSession>, SpeechError> {
        let url = self.settings.endpoint_url.trim();
        if url.is_empty() {
            return Err(SpeechError::recognizer(anyhow::anyhow!(
                "Configure a Whisper API endpoint URL in Settings."
            )));
        }
        if resolve_stt_api_key(&self.settings).is_none() && !is_local_endpoint(url) {
            let lower = url.to_ascii_lowercase();
            if lower.contains("groq.com") {
                return Err(SpeechError::recognizer(anyhow::anyhow!(
                    "Missing Groq API key. Add one in Settings or export GROQ_API_KEY."
                )));
            } else if lower.contains("openai.com") {
                return Err(SpeechError::recognizer(anyhow::anyhow!(
                    "Missing OpenAI API key. Add one in Settings or export OPENAI_API_KEY."
                )));
            }
        }
        sink.ready(cx);
        Ok(Box::new(OpenAiRecognitionSession {
            settings: self.settings.clone(),
            sink,
            samples: Vec::with_capacity(SPEECH_SAMPLE_RATE as usize * 5),
            pending_task: None,
        }))
    }
}

impl RecognitionSession for OpenAiRecognitionSession {
    fn push_audio(&mut self, samples: &[i16], _cx: &mut App) {
        let remaining = MAX_RECORDING_SAMPLES.saturating_sub(self.samples.len());
        if remaining > 0 {
            let take = samples.len().min(remaining);
            self.samples.extend_from_slice(&samples[..take]);
        }
    }

    fn finish(&mut self, cx: &mut App) {
        let samples = std::mem::take(&mut self.samples);
        if samples.is_empty() {
            self.sink.finish(cx);
            return;
        }
        let settings = self.settings.clone();
        let sink = self.sink.clone();
        let wav_bytes = encode_wav_pcm16(&samples, SPEECH_SAMPLE_RATE, SPEECH_CHANNELS);

        self.pending_task = Some(cx.spawn(async move |cx| {
            let result = cx
                .background_executor()
                .spawn(async move { transcribe_openai_compatible(&settings, &wav_bytes) })
                .await;
            cx.update(|cx| match result {
                Ok(text) => {
                    if !text.is_empty() {
                        sink.phrase(text, cx);
                    }
                    sink.finish(cx);
                }
                Err(err) => {
                    sink.error(SpeechError::recognizer(err), cx);
                }
            });
        }));
    }
}

/// Callback invoked on the GPUI main thread when an [`AudioClipRecognizer`] finishes saving a WAV.
pub type OnAudioClipCallback = Rc<dyn Fn(PathBuf, &mut App)>;

/// [`SpeechRecognizer`] that records 16 kHz mono WAV audio and attaches it directly to the prompt
/// (so ACP v2 agents advertising `capabilities.prompt.audio` receive native `ContentBlock::Audio`).
#[derive(Clone)]
pub struct AudioClipRecognizer {
    on_clip: OnAudioClipCallback,
}

impl AudioClipRecognizer {
    pub fn new(on_clip: OnAudioClipCallback) -> Self {
        Self { on_clip }
    }
}

struct AudioClipSession {
    on_clip: OnAudioClipCallback,
    sink: SpeechSink,
    samples: Vec<i16>,
    pending_task: Option<Task<()>>,
}

impl SpeechRecognizer for AudioClipRecognizer {
    fn audio_format(&self) -> AudioFormat {
        AudioFormat::new(SPEECH_SAMPLE_RATE, SPEECH_CHANNELS)
    }

    fn start(
        &self,
        sink: SpeechSink,
        cx: &mut App,
    ) -> std::result::Result<Box<dyn RecognitionSession>, SpeechError> {
        sink.ready(cx);
        Ok(Box::new(AudioClipSession {
            on_clip: self.on_clip.clone(),
            sink,
            samples: Vec::with_capacity(SPEECH_SAMPLE_RATE as usize * 5),
            pending_task: None,
        }))
    }
}

impl RecognitionSession for AudioClipSession {
    fn push_audio(&mut self, samples: &[i16], _cx: &mut App) {
        let remaining = MAX_RECORDING_SAMPLES.saturating_sub(self.samples.len());
        if remaining > 0 {
            let take = samples.len().min(remaining);
            self.samples.extend_from_slice(&samples[..take]);
        }
    }

    fn finish(&mut self, cx: &mut App) {
        let samples = std::mem::take(&mut self.samples);
        if samples.is_empty() {
            self.sink.finish(cx);
            return;
        }
        let wav_bytes = encode_wav_pcm16(&samples, SPEECH_SAMPLE_RATE, SPEECH_CHANNELS);
        let dir = voice_clip_temp_dir();
        let on_clip = self.on_clip.clone();
        let sink = self.sink.clone();

        self.pending_task = Some(cx.spawn(async move |cx| {
            let result = cx
                .background_executor()
                .spawn(async move { save_voice_clip_wav(&dir, &wav_bytes) })
                .await;
            cx.update(|cx| match result {
                Ok(path) => {
                    on_clip(path, cx);
                    sink.finish(cx);
                }
                Err(err) => {
                    sink.error(SpeechError::recognizer(err), cx);
                }
            });
        }));
    }
}

/// Build a [`SpeechState`] configured for `settings`.
pub fn build_speech_state(
    settings: &SpeechSettings,
    on_audio_clip: OnAudioClipCallback,
    cx: &mut Context<SpeechState>,
) -> SpeechState {
    match settings.backend {
        SpeechBackend::System => {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if let Some(locale) = settings
                .language
                .as_deref()
                .map(str::trim)
                .filter(|l| !l.is_empty())
            {
                let recognizer =
                    gpui_kit::component::speech::SystemRecognizer::new().locale(locale.to_string());
                return SpeechState::new(cx)
                    .system_fallback(true)
                    .recognizer(recognizer);
            }
            SpeechState::new(cx).system_fallback(true)
        }
        SpeechBackend::OpenAiCompatible => SpeechState::new(cx)
            .system_fallback(false)
            .stop_timeout(Duration::from_secs(35))
            .recognizer(OpenAiSpeechRecognizer::new(settings.clone())),
        SpeechBackend::AudioClip => SpeechState::new(cx)
            .system_fallback(false)
            .stop_timeout(Duration::from_secs(10))
            .recognizer(AudioClipRecognizer::new(on_audio_clip)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    #[test]
    fn encode_wav_pcm16_produces_valid_riff_wave_header_and_samples() {
        let samples = [0i16, 16_384, -16_384, i16::MAX, i16::MIN];
        let wav = encode_wav_pcm16(&samples, 16_000, 1);

        assert_eq!(wav.len(), 44 + samples.len() * 2);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 10);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 10);

        let decoded: Vec<i16> = wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| i16::from_le_bytes(c))
            .collect();
        assert_eq!(decoded, samples);
    }

    #[test]
    fn is_local_endpoint_detects_loopback_hosts() {
        assert!(is_local_endpoint(
            "http://localhost:8080/v1/audio/transcriptions"
        ));
        assert!(is_local_endpoint(
            "http://127.0.0.1:8000/v1/audio/transcriptions"
        ));
        assert!(is_local_endpoint(
            "http://[::1]:8080/v1/audio/transcriptions"
        ));
        assert!(!is_local_endpoint(
            "https://api.openai.com/v1/audio/transcriptions"
        ));
        assert!(!is_local_endpoint(
            "https://api.groq.com/openai/v1/audio/transcriptions"
        ));
    }

    #[test]
    fn parse_transcription_response_handles_json_and_plain_text() {
        assert_eq!(
            parse_transcription_response(r#"{"text": "  Hello world.  "}"#),
            "Hello world."
        );
        assert_eq!(
            parse_transcription_response("plain transcript\n"),
            "plain transcript"
        );
        assert_eq!(parse_transcription_response("   "), "");
    }

    #[test]
    fn merge_dictation_text_inserts_space_when_needed() {
        assert_eq!(merge_dictation_text("", "hello"), "hello");
        assert_eq!(
            merge_dictation_text("Fix bug", "in parser"),
            "Fix bug in parser"
        );
        assert_eq!(
            merge_dictation_text("Fix bug ", "in parser"),
            "Fix bug in parser"
        );
        assert_eq!(merge_dictation_text("Line 1\n", "Line 2"), "Line 1\nLine 2");
        assert_eq!(merge_dictation_text("Keep me", "   "), "Keep me");
    }

    #[test]
    fn transcribe_openai_compatible_roundtrips_against_local_http_server() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).expect("read");
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&req_buf[..pos]);
                    let content_len: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if req_buf.len() >= pos + 4 + content_len {
                        break;
                    }
                }
            }
            let req_text = String::from_utf8_lossy(&req_buf);
            assert!(req_text.contains("POST /v1/audio/transcriptions"));
            assert!(
                req_text
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-secret-key"),
                "missing auth header in:\n{req_text}"
            );
            assert!(req_text.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo"));
            assert!(req_text.contains("name=\"language\"\r\n\r\nde"));
            assert!(req_text.contains("filename=\"audio.wav\""));
            assert!(req_text.contains("RIFF"));

            let body = r#"{"text":"Hallo Welt from local server"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).expect("write response");
        });

        let settings = SpeechSettings {
            backend: SpeechBackend::OpenAiCompatible,
            endpoint_url: format!("http://{addr}/v1/audio/transcriptions"),
            model: "whisper-large-v3-turbo".into(),
            api_key: Some("test-secret-key".into()),
            language: Some("de".into()),
        };
        let wav = encode_wav_pcm16(&[0, 1000, -1000, 500], 16_000, 1);
        let text = transcribe_openai_compatible(&settings, &wav).expect("transcription succeeds");
        assert_eq!(text, "Hallo Welt from local server");

        server.join().expect("server thread finished");
    }

    #[test]
    fn transcribe_openai_compatible_surfaces_http_error_message() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"error":{"message":"Invalid API key"}}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(resp.as_bytes())
                .expect("write error response");
        });

        let settings = SpeechSettings {
            backend: SpeechBackend::OpenAiCompatible,
            endpoint_url: format!("http://{addr}/v1/audio/transcriptions"),
            model: "whisper-1".into(),
            api_key: Some("bad-key".into()),
            language: None,
        };
        let wav = encode_wav_pcm16(&[0, 100], 16_000, 1);
        let err = transcribe_openai_compatible(&settings, &wav).unwrap_err();
        assert!(err.to_string().contains("401"), "err was: {err}");
        assert!(
            err.to_string().contains("Invalid API key"),
            "err was: {err}"
        );

        server.join().expect("server thread finished");
    }

    #[test]
    fn save_voice_clip_wav_writes_valid_audio_file() {
        let dir = std::env::temp_dir().join(format!("agentpool-voice-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let wav = encode_wav_pcm16(&[1, 2, 3, 4], 16_000, 1);
        let path = save_voice_clip_wav(&dir, &wav).expect("save wav");
        assert!(path.exists());
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("wav"));
        assert_eq!(std::fs::read(&path).unwrap(), wav);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
