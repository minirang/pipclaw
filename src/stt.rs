//! Speech to text: record the default microphone, then run the configured whisper command.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat};

use crate::config::SttConfig;
use crate::ipc::{self, Request};
use crate::platform;

/// Split on whitespace; double quotes group. Backslashes are literal (Windows paths).
pub fn split_args(template: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut in_quotes = false;
    for c in template.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(cur);
    }
    out
}

/// Split the template and substitute `{model}` / `{wav}` in every argument.
pub fn render_cmd(template: &str, model: &str, wav: &Path) -> anyhow::Result<Vec<String>> {
    let args = split_args(template);
    if args.is_empty() {
        bail!("set a speech-to-text command first (settings: Voice command, or [stt] whisper_cmd in config.toml)");
    }
    let wav = wav.to_string_lossy();
    Ok(args.into_iter().map(|a| a.replace("{model}", model).replace("{wav}", &wav)).collect())
}

/// Average channels to mono, then linearly resample to 16 kHz.
pub fn to_mono_16k(samples: &[f32], channels: u16, rate: u32) -> Vec<i16> {
    const TARGET: u32 = 16_000;
    let ch = channels.max(1) as usize;
    let mono: Vec<f32> = samples.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect();
    if mono.is_empty() || rate == 0 {
        return Vec::new();
    }
    let out_len = (mono.len() as u64 * TARGET as u64 / rate as u64) as usize;
    let step = rate as f64 / TARGET as f64;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * step;
            let idx = pos as usize;
            let frac = (pos - idx as f64) as f32;
            let a = mono[idx.min(mono.len() - 1)];
            let b = mono[(idx + 1).min(mono.len() - 1)];
            let v = a + (b - a) * frac;
            (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
        })
        .collect()
}

fn capture<T>(device: &cpal::Device, config: cpal::StreamConfig, seconds: u32) -> anyhow::Result<Vec<f32>>
where
    T: Sample + cpal::SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let buf = Arc::new(Mutex::new(Vec::<f32>::new()));
    let sink = Arc::clone(&buf);
    let stream = device
        .build_input_stream(
            config,
            move |data: &[T], _: &_| {
                if let Ok(mut b) = sink.lock() {
                    b.extend(data.iter().map(|s| f32::from_sample(*s)));
                }
            },
            |e| eprintln!("recording stream error: {e}"),
            None,
        )
        .map_err(|e| anyhow!("cannot start recording: {e}"))?;
    stream.play().map_err(|e| anyhow!("cannot start recording: {e}"))?;
    std::thread::sleep(Duration::from_secs(seconds as u64));
    drop(stream);
    let samples = std::mem::take(&mut *buf.lock().map_err(|_| anyhow!("recording buffer error"))?);
    Ok(samples)
}

/// What to record: the microphone, or what the PC is playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Mic,
    /// The default speakers' output (WASAPI loopback on Windows).
    System,
}

/// Record the default input device for `seconds` into a 16 kHz mono i16 wav.
pub fn record_wav(seconds: u32, path: &Path) -> anyhow::Result<()> {
    record_wav_from(Source::Mic, seconds, path)
}

/// Record `source` for `seconds` into a 16 kHz mono i16 wav.
pub fn record_wav_from(source: Source, seconds: u32, path: &Path) -> anyhow::Result<()> {
    let host = cpal::default_host();
    let (device, supported) = match source {
        Source::Mic => {
            let d = host.default_input_device().ok_or_else(|| anyhow!("no microphone (default input device) found"))?;
            let c = d.default_input_config().map_err(|e| anyhow!("cannot read the microphone settings: {e}"))?;
            (d, c)
        }
        Source::System => {
            // An input stream on an output device records what it plays.
            let d = host.default_output_device().ok_or_else(|| anyhow!("no speakers (default output device) found"))?;
            let c = d.default_output_config().map_err(|e| anyhow!("cannot read the speaker settings: {e}"))?;
            (d, c)
        }
    };
    let (channels, rate, format) = (supported.channels(), supported.sample_rate(), supported.sample_format());
    let config: cpal::StreamConfig = supported.into();
    let samples = match format {
        SampleFormat::F32 => capture::<f32>(&device, config, seconds)?,
        SampleFormat::I16 => capture::<i16>(&device, config, seconds)?,
        SampleFormat::I32 => capture::<i32>(&device, config, seconds)?,
        SampleFormat::U16 => capture::<u16>(&device, config, seconds)?,
        other => bail!("unsupported audio sample format: {other}"),
    };
    let pcm = to_mono_16k(&samples, channels, rate);
    if pcm.is_empty() {
        bail!("no audio was recorded");
    }
    let spec = hound::WavSpec { channels: 1, sample_rate: 16_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(path, spec).context("cannot create the wav file")?;
    for s in pcm {
        w.write_sample(s)?;
    }
    w.finalize()?;
    Ok(())
}

struct TempWav(std::path::PathBuf);
impl Drop for TempWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Record, run whisper, return the joined transcript lines. Tells a running
/// GUI that recording started (for `--action stt`, where Claude records).
pub fn transcribe(cfg: &SttConfig, seconds: Option<u32>) -> anyhow::Result<String> {
    transcribe_with(cfg, seconds, true)
}

/// `transcribe`, optionally without the GUI notice (the GUI's own mic button
/// shows recording state itself).
pub fn transcribe_with(cfg: &SttConfig, seconds: Option<u32>, notify_gui: bool) -> anyhow::Result<String> {
    transcribe_from(cfg, seconds, Source::Mic, notify_gui)
}

/// Record `source`, run whisper, return the transcript.
pub fn transcribe_from(cfg: &SttConfig, seconds: Option<u32>, source: Source, notify_gui: bool) -> anyhow::Result<String> {
    let secs = seconds.unwrap_or(cfg.record_seconds).max(1);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let wav = TempWav(std::env::temp_dir().join(format!("pipclaw-{}-{nanos}.wav", std::process::id())));
    // Validate the command template before touching the microphone.
    let argv = render_cmd(&cfg.whisper_cmd, &cfg.model, &wav.0)?;

    if notify_gui {
        ipc::notify_bounded(
            &platform::socket_name(),
            Request::Notify {
                text: match source {
                    Source::Mic => format!("Recording ({secs}s)"),
                    Source::System => format!("Listening to PC sound ({secs}s)"),
                },
            },
            ipc::NOTIFY_TIMEOUT,
        );
    }
    record_wav_from(source, secs, &wav.0)?;

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    platform::no_console(&mut cmd);
    let out = cmd.output().with_context(|| format!("cannot run the speech-to-text command: {}", argv[0]))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("the speech-to-text command failed ({}): {}", out.status, err.trim());
    }
    let text = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_keeps_backslashes_and_quotes() {
        assert_eq!(
            split_args(r#""C:\my tools\w.exe" -m {model} -f {wav}"#),
            vec![r"C:\my tools\w.exe", "-m", "{model}", "-f", "{wav}"]
        );
    }

    #[test]
    fn render_substitutes() {
        let v = render_cmd(r#""C:\my tools\w.exe" -m {model} -f {wav}"#, "m.bin", Path::new(r"C:\t\a.wav")).unwrap();
        assert_eq!(v, vec![r"C:\my tools\w.exe", "-m", "m.bin", "-f", r"C:\t\a.wav"]);
    }

    #[test]
    fn render_empty_errs() {
        assert!(render_cmd("", "m", Path::new("a.wav")).unwrap_err().to_string().contains("whisper_cmd"));
        assert!(render_cmd("   ", "m", Path::new("a.wav")).is_err());
    }

    #[test]
    fn resample_length() {
        assert_eq!(to_mono_16k(&vec![0.0; 96000], 2, 48000).len(), 16000);
    }

    #[test]
    fn mono_average() {
        assert_eq!(to_mono_16k(&[1.0, -1.0], 2, 16000), vec![0]);
    }

    /// Records 1 s of what the speakers play (needs an audio device; run with --ignored).
    #[test]
    #[ignore]
    fn records_system_audio() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("loop.wav");
        match record_wav_from(Source::System, 1, &p) {
            Ok(()) => assert!(hound::WavReader::open(&p).unwrap().duration() > 8000),
            // Silence produces no loopback packets on some drivers.
            Err(e) => assert!(e.to_string().contains("no audio was recorded"), "{e:#}"),
        }
    }
}
