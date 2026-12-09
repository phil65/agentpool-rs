//! GPUI voice input adapter over [`agentpool_core::speech`].
//!
//! Bridges `gpui_kit::component::speech` (`SpeechRecognizer`, `SpeechState`) to the
//! UI-framework-agnostic WAV encoder, OpenAI-compatible HTTP transcription client,
//! and temporary voice-clip storage in `agentpool-core`.

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use agentpool_core::{
    settings::{SpeechBackend, SpeechSettings},
    speech::{
        MAX_RECORDING_SAMPLES, SPEECH_CHANNELS, SPEECH_SAMPLE_RATE, encode_wav_pcm16,
        is_local_endpoint, resolve_stt_api_key, save_voice_clip_wav, transcribe_openai_compatible,
        voice_clip_temp_dir,
    },
};
use gpui_kit::{
    App, Context, Task,
    component::speech::{
        AudioFormat, RecognitionSession, SpeechError, SpeechRecognizer, SpeechSink, SpeechState,
    },
};

pub use agentpool_core::speech::merge_dictation_text;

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
