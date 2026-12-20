//! Lightweight `cpal` microphone recorder targeting 16 kHz mono PCM16 for `agentpool-core::speech`.
//!
//! Runs the non-`Send` `cpal::Stream` on a dedicated capture thread controlled by an `AtomicBool`,
//! keeping `AppState` completely `Send`-clean and avoiding blocking the Rune UI thread.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentpool_core::speech::{MAX_RECORDING_SAMPLES, SPEECH_SAMPLE_RATE};
use agentpool_core::thread::DecodedWav;
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{SampleFormat, StreamConfig};

/// Handle to an active microphone recording session.
pub struct MicRecorder {
    stop_flag: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<Result<Vec<i16>, String>>>,
}

impl MicRecorder {
    /// Open the default OS input device and start capturing audio into a 16 kHz mono PCM16 buffer.
    pub fn start() -> Result<Self, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let join = std::thread::Builder::new()
            .name("agentpool-mic".into())
            .spawn(move || capture_loop(stop_bg, ready_tx))
            .map_err(|err| format!("Failed to spawn microphone thread: {err}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                Err("Timed out initializing microphone input.".into())
            }
        }
    }

    /// Stop recording and return the captured 16 kHz mono PCM16 samples.
    pub fn stop(mut self) -> Result<Vec<i16>, String> {
        self.stop_flag.store(true, Ordering::Release);
        match self.join.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| "Microphone capture thread panicked.".to_string())?,
            None => Ok(Vec::new()),
        }
    }
}

impl Drop for MicRecorder {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

fn capture_loop(
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) -> Result<Vec<i16>, String> {
    let host = cpal::default_host();
    let Some(device) = host.default_input_device() else {
        let msg = "No default microphone input device found.".to_string();
        let _ = ready_tx.send(Err(msg.clone()));
        return Err(msg);
    };

    let supported = match device.default_input_config() {
        Ok(cfg) => cfg,
        Err(err) => {
            let msg = format!("Failed to query default microphone config: {err}");
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }
    };

    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let src_rate = config.sample_rate.max(1);
    let src_channels = usize::from(config.channels.max(1));

    let mono_f32: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(
        (src_rate as usize).saturating_mul(10),
    )));
    // Hard cap raw samples proportional to MAX_RECORDING_SAMPLES so memory stays bounded.
    let max_raw_samples = ((MAX_RECORDING_SAMPLES as u64).saturating_mul(u64::from(src_rate))
        / u64::from(SPEECH_SAMPLE_RATE))
    .max(SPEECH_SAMPLE_RATE as u64) as usize;

    let buf_cb = Arc::clone(&mono_f32);
    let err_cb = |err: cpal::Error| {
        tracing::warn!("cpal input stream error: {err}");
    };

    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _| push_mono_f32(&buf_cb, data, src_channels, max_raw_samples),
            err_cb,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _| {
                let converted: Vec<f32> = data.iter().map(|&s| f32::from(s) / 32768.0).collect();
                push_mono_f32(&buf_cb, &converted, src_channels, max_raw_samples);
            },
            err_cb,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            config,
            move |data: &[u16], _| {
                let converted: Vec<f32> = data
                    .iter()
                    .map(|&s| (f32::from(s) - 32768.0) / 32768.0)
                    .collect();
                push_mono_f32(&buf_cb, &converted, src_channels, max_raw_samples);
            },
            err_cb,
            None,
        ),
        other => {
            let msg = format!("Unsupported microphone sample format: {other:?}");
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }
    };

    let stream = match stream {
        Ok(s) => s,
        Err(err) => {
            let msg = format!("Failed to open microphone input stream: {err}");
            let _ = ready_tx.send(Err(msg.clone()));
            return Err(msg);
        }
    };

    if let Err(err) = stream.play() {
        let msg = format!("Failed to start microphone stream: {err}");
        let _ = ready_tx.send(Err(msg.clone()));
        return Err(msg);
    }

    let _ = ready_tx.send(Ok(()));

    while !stop_flag.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(stream);

    let raw = mono_f32.lock().map(|g| g.clone()).unwrap_or_default();
    Ok(resample_to_pcm16(&raw, src_rate, SPEECH_SAMPLE_RATE))
}

fn push_mono_f32(dst: &Mutex<Vec<f32>>, interleaved: &[f32], channels: usize, cap: usize) {
    let Ok(mut guard) = dst.lock() else {
        return;
    };
    if guard.len() >= cap {
        return;
    }
    let ch = channels.max(1);
    for frame in interleaved.chunks(ch) {
        if guard.len() >= cap {
            break;
        }
        let sum: f32 = frame.iter().copied().sum();
        guard.push(sum / (frame.len() as f32));
    }
}

/// Linearly resample mono f32 samples from `src_rate` to `dst_rate` and quantize to PCM16.
pub fn resample_to_pcm16(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<i16> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return input
            .iter()
            .take(MAX_RECORDING_SAMPLES)
            .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
            .collect();
    }
    let ratio = (src_rate as f64) / (dst_rate as f64);
    let out_len = (((input.len() as f64) / ratio).floor() as usize).min(MAX_RECORDING_SAMPLES);
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) * ratio;
        let idx = (pos.floor() as usize).min(input.len() - 1);
        let next = (idx + 1).min(input.len() - 1);
        let frac = (pos - (idx as f64)) as f32;
        let sample = input[idx] * (1.0 - frac) + input[next] * frac;
        out.push((sample.clamp(-1.0, 1.0) * 32767.0).round() as i16);
    }
    out
}

/// Handle to an active audio clip playback session driven by `cpal` on a background thread.
pub struct AudioPlayer {
    stop_flag: Arc<AtomicBool>,
}

impl AudioPlayer {
    /// Start playing `wav` on the default OS audio output device.
    ///
    /// Invokes `on_finished` once playback reaches the end naturally (or on error).
    pub fn start(wav: DecodedWav, on_finished: Box<dyn FnOnce() + Send>) -> Result<Self, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        std::thread::Builder::new()
            .name("agentpool-audio-out".into())
            .spawn(move || playback_loop(wav, stop_bg, ready_tx, on_finished))
            .map_err(|err| format!("Failed to spawn audio playback thread: {err}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self { stop_flag }),
            Ok(Err(err)) => Err(err),
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                Err("Timed out initializing audio output.".into())
            }
        }
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

fn playback_loop(
    wav: DecodedWav,
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
    on_finished: Box<dyn FnOnce() + Send>,
) {
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        let _ = ready_tx.send(Err("No default audio output device found.".into()));
        return;
    };
    let supported = match device.default_output_config() {
        Ok(cfg) => cfg,
        Err(err) => {
            let _ = ready_tx.send(Err(format!(
                "Failed to query default audio output config: {err}"
            )));
            return;
        }
    };

    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let dst_rate = config.sample_rate.max(1);
    let dst_channels = usize::from(config.channels.max(1));

    let samples = Arc::new(resample_interleaved_f32(&wav, dst_rate, dst_channels));
    let total = samples.len();
    let cursor = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));

    let err_cb = |err: cpal::Error| {
        tracing::warn!("cpal output stream error: {err}");
    };

    let s_buf = Arc::clone(&samples);
    let s_cur = Arc::clone(&cursor);
    let s_done = Arc::clone(&done);
    let s_stop = Arc::clone(&stop_flag);

    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            config,
            move |out: &mut [f32], _| {
                if s_stop.load(Ordering::Acquire) {
                    out.fill(0.0);
                    s_done.store(true, Ordering::Release);
                    return;
                }
                let start = s_cur.load(Ordering::Acquire);
                let mut pos = start;
                for slot in out.iter_mut() {
                    if pos < s_buf.len() {
                        *slot = s_buf[pos];
                        pos += 1;
                    } else {
                        *slot = 0.0;
                    }
                }
                s_cur.store(pos, Ordering::Release);
                if pos >= s_buf.len() {
                    s_done.store(true, Ordering::Release);
                }
            },
            err_cb,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            config,
            move |out: &mut [i16], _| {
                if s_stop.load(Ordering::Acquire) {
                    out.fill(0);
                    s_done.store(true, Ordering::Release);
                    return;
                }
                let start = s_cur.load(Ordering::Acquire);
                let mut pos = start;
                for slot in out.iter_mut() {
                    if pos < s_buf.len() {
                        *slot = (s_buf[pos].clamp(-1.0, 1.0) * 32767.0).round() as i16;
                        pos += 1;
                    } else {
                        *slot = 0;
                    }
                }
                s_cur.store(pos, Ordering::Release);
                if pos >= s_buf.len() {
                    s_done.store(true, Ordering::Release);
                }
            },
            err_cb,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            config,
            move |out: &mut [u16], _| {
                if s_stop.load(Ordering::Acquire) {
                    out.fill(32768);
                    s_done.store(true, Ordering::Release);
                    return;
                }
                let start = s_cur.load(Ordering::Acquire);
                let mut pos = start;
                for slot in out.iter_mut() {
                    if pos < s_buf.len() {
                        *slot = ((s_buf[pos].clamp(-1.0, 1.0) * 32767.0) + 32768.0).round() as u16;
                        pos += 1;
                    } else {
                        *slot = 32768;
                    }
                }
                s_cur.store(pos, Ordering::Release);
                if pos >= s_buf.len() {
                    s_done.store(true, Ordering::Release);
                }
            },
            err_cb,
            None,
        ),
        other => {
            let _ = ready_tx.send(Err(format!(
                "Unsupported audio output sample format: {other:?}"
            )));
            return;
        }
    };

    let stream = match stream {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("Failed to open audio output stream: {err}")));
            return;
        }
    };
    if let Err(err) = stream.play() {
        let _ = ready_tx.send(Err(format!("Failed to start audio output stream: {err}")));
        return;
    }

    let _ = ready_tx.send(Ok(()));

    while !stop_flag.load(Ordering::Acquire)
        && !done.load(Ordering::Acquire)
        && cursor.load(Ordering::Acquire) < total
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    // Brief drain so the final output buffer reaches speakers cleanly unless explicitly stopped.
    if !stop_flag.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(40));
    }
    drop(stream);
    if !stop_flag.load(Ordering::Acquire) {
        on_finished();
    }
}

fn resample_interleaved_f32(wav: &DecodedWav, dst_rate: u32, dst_channels: usize) -> Vec<f32> {
    let src_ch = usize::from(wav.channels.max(1));
    let src_frames = wav.samples_f32.len() / src_ch;
    if src_frames == 0 || wav.sample_rate == 0 || dst_rate == 0 || dst_channels == 0 {
        return Vec::new();
    }
    let ratio = (wav.sample_rate as f64) / (dst_rate as f64);
    let dst_frames = (((src_frames as f64) / ratio).floor() as usize).max(1);
    let mut out = Vec::with_capacity(dst_frames.saturating_mul(dst_channels));
    for f in 0..dst_frames {
        let pos = (f as f64) * ratio;
        let idx = (pos.floor() as usize).min(src_frames - 1);
        let next = (idx + 1).min(src_frames - 1);
        let frac = (pos - (idx as f64)) as f32;
        for ch in 0..dst_channels {
            let sc = ch % src_ch;
            let a = wav.samples_f32[idx * src_ch + sc];
            let b = wav.samples_f32[next * src_ch + sc];
            out.push(a * (1.0 - frac) + b * frac);
        }
    }
    out
}
