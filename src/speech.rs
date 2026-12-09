//! Lightweight `cpal` microphone recorder targeting 16 kHz mono PCM16 for `agentpool-core::speech`.
//!
//! Runs the non-`Send` `cpal::Stream` on a dedicated capture thread controlled by an `AtomicBool`,
//! keeping `AppState` completely `Send`-clean and avoiding blocking the Rune UI thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentpool_core::speech::{MAX_RECORDING_SAMPLES, SPEECH_SAMPLE_RATE};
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
    let src_rate = config.sample_rate.0.max(1);
    let src_channels = usize::from(config.channels.max(1));

    let mono_f32: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(
        (src_rate as usize).saturating_mul(10),
    )));
    // Hard cap raw samples proportional to MAX_RECORDING_SAMPLES so memory stays bounded.
    let max_raw_samples = ((MAX_RECORDING_SAMPLES as u64)
        .saturating_mul(u64::from(src_rate))
        / u64::from(SPEECH_SAMPLE_RATE))
    .max(SPEECH_SAMPLE_RATE as u64) as usize;

    let buf_cb = Arc::clone(&mono_f32);
    let err_cb = |err: cpal::StreamError| {
        tracing::warn!("cpal input stream error: {err}");
    };

    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _| push_mono_f32(&buf_cb, data, src_channels, max_raw_samples),
            err_cb,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _| {
                let converted: Vec<f32> = data.iter().map(|&s| f32::from(s) / 32768.0).collect();
                push_mono_f32(&buf_cb, &converted, src_channels, max_raw_samples);
            },
            err_cb,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            &config,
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

    let raw = mono_f32
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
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
