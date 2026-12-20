//! Native microphone capture for Windows and macOS (WASAPI / CoreAudio via `cpal`).
//! Linux keeps using `parecord`/`arecord`/`pw-record`. Output format is identical for every
//! backend: raw 16 kHz mono signed 16-bit little-endian PCM, so the VAD/STT pipeline is shared.

use std::io::Write;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};

use crate::audio_pcm::{Resampler, TARGET_RATE, f32_to_s16le, i16_to_f32, to_mono, u16_to_f32};

pub fn list_devices() -> Vec<String> {
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| d.name().ok());
    host.input_devices()
        .map(|it| {
            it.filter_map(|d| d.name().ok())
                .map(|n| if Some(&n) == default.as_ref() { format!("{n}  (default)") } else { n })
                .collect()
        })
        .unwrap_or_default()
}

fn pick_device(host: &cpal::Host, wanted: &str) -> Result<cpal::Device, String> {
    let w = wanted.trim().to_lowercase();
    if w.is_empty() {
        return host.default_input_device().ok_or_else(|| {
            "no default microphone found (check Windows Settings > Privacy > Microphone, and that a mic is plugged in)".into()
        });
    }
    host.input_devices()
        .map_err(|e| format!("cannot list input devices: {e}"))?
        .find(|d| d.name().is_ok_and(|n| n.to_lowercase().contains(&w)))
        .ok_or_else(|| format!("no input device matching '{wanted}' (run `jarvis-live mic-stream --list`)"))
}

/// Streams the microphone to stdout as 16 kHz mono s16le until stdout closes (parent killed it).
pub fn stream_to_stdout(device: &str) -> Result<(), String> {
    let host = cpal::default_host();
    let dev = pick_device(&host, device)?;
    let supported = dev.default_input_config().map_err(|e| format!("cannot read mic format: {e}"))?;
    let (rate, channels, format) = (supported.sample_rate().0, supported.channels() as usize, supported.sample_format());
    let config: StreamConfig = supported.into();
    eprintln!(
        "[mic-stream] {} @ {rate} Hz x{channels} {format:?} -> 16000 Hz mono",
        dev.name().unwrap_or_default()
    );

    let (tx, rx) = channel::<Vec<u8>>();
    let mut resampler = Resampler::new(rate, TARGET_RATE);
    let mut emit = move |mono: Vec<f32>| {
        let _ = tx.send(f32_to_s16le(&resampler.process(&mono)));
    };
    let err_fn = |e| eprintln!("[mic-stream] stream error: {e}");
    let stream = match format {
        SampleFormat::F32 => dev.build_input_stream(&config, move |d: &[f32], _| emit(to_mono(d, channels)), err_fn, None),
        SampleFormat::I16 => dev.build_input_stream(
            &config,
            move |d: &[i16], _| emit(to_mono(&d.iter().map(|&s| i16_to_f32(s)).collect::<Vec<_>>(), channels)),
            err_fn,
            None,
        ),
        SampleFormat::U16 => dev.build_input_stream(
            &config,
            move |d: &[u16], _| emit(to_mono(&d.iter().map(|&s| u16_to_f32(s)).collect::<Vec<_>>(), channels)),
            err_fn,
            None,
        ),
        other => return Err(format!("unsupported microphone sample format {other:?}")),
    }
    .map_err(|e| format!("cannot open microphone: {e} (is microphone access allowed for desktop apps?)"))?;
    stream.play().map_err(|e| format!("cannot start microphone: {e}"))?;

    let mut out = std::io::stdout().lock();
    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(bytes) => {
                if out.write_all(&bytes).and_then(|_| out.flush()).is_err() {
                    return Ok(()); // reader went away
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err("microphone produced no audio for 5 s (muted, disconnected, or access denied)".into());
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}
