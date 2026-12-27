//! Audio output backends for decoded PCM.
//!
//! [`open_default_output`] opens the system default playback device through
//! `cpal` (ALSA/PipeWire/PulseAudio on Linux, WASAPI on Windows, CoreAudio on
//! macOS), buffers decoded 16-bit PCM in a bounded ring buffer and streams it
//! from the real-time audio callback. If no device is available (headless
//! servers, containers, CI) it logs a warning and falls back to
//! [`NullAudioSink`] so the rest of the pipeline keeps working.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::audio::{AudioSink, NullAudioSink};

/// Maximum amount of PCM kept queued per channel (~1.5 s). When the consumer
/// falls behind, the oldest samples are dropped so audio stays live.
fn max_queue_samples(sample_rate: u32, channels: u16) -> usize {
    sample_rate as usize * channels.max(1) as usize * 3 / 2
}

struct PcmQueue {
    samples: Mutex<VecDeque<i16>>,
    space: Condvar,
    max: usize,
    stopped: AtomicBool,
}

impl PcmQueue {
    fn new(sample_rate: u32, channels: u16) -> Arc<Self> {
        Arc::new(Self {
            samples: Mutex::new(VecDeque::with_capacity(max_queue_samples(
                sample_rate,
                channels,
            ))),
            space: Condvar::new(),
            max: max_queue_samples(sample_rate, channels),
            stopped: AtomicBool::new(false),
        })
    }

    fn push(&self, data: &[i16]) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let mut q = self.samples.lock().unwrap();
        if data.len() >= self.max {
            q.clear();
            q.extend(data[data.len() - self.max..].iter().copied());
        } else {
            let overflow = (q.len() + data.len()).saturating_sub(self.max);
            if overflow > 0 {
                q.drain(..overflow);
            }
            q.extend(data.iter().copied());
        }
        self.space.notify_one();
    }

    /// Drain available samples into `out`, zero-filling any underrun. This is
    /// called from the real-time audio callback, so it never blocks.
    fn fill<T>(&self, out: &mut [T])
    where
        T: cpal::SizedSample + cpal::FromSample<i16>,
    {
        let mut q = self.samples.lock().unwrap();
        for slot in out.iter_mut() {
            let v = q.pop_front().unwrap_or(0);
            *slot = T::from_sample(v);
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.space.notify_all();
    }
}

struct CpalSink {
    queue: Arc<PcmQueue>,
    /// Kept alive for as long as the sink exists.
    _stream: cpal::Stream,
}

impl AudioSink for CpalSink {
    fn write(&mut self, samples: &[i16], _sample_rate: u32, _channels: u16) {
        self.queue.push(samples);
    }
}

impl Drop for CpalSink {
    fn drop(&mut self) {
        self.queue.stop();
    }
}

/// Open the default playback device. Returns the sink and a human-readable
/// backend description for logs/HUDs.
pub fn open_default_output(sample_rate: u32, channels: u16) -> (Box<dyn AudioSink>, String) {
    match try_open_cpal(sample_rate, channels) {
        Ok((sink, backend)) => (Box::new(sink), backend),
        Err(e) => {
            log::warn!(
                target: "kairo::audio",
                "audio output unavailable ({e}); decoded audio will be discarded"
            );
            (
                Box::new(NullAudioSink::default()),
                "null (no audio output device)".into(),
            )
        }
    }
}

fn try_open_cpal(sample_rate: u32, channels: u16) -> Result<(CpalSink, String), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "no default output device".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("no output config: {e}"))?;
    let format = supported.sample_format();
    let device_name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "default output".into());
    let config = cpal::StreamConfig {
        channels,
        sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let queue = PcmQueue::new(sample_rate, channels);
    let err_queue = queue.clone();
    let err_fn = move |err: cpal::Error| {
        log::warn!(target: "kairo::audio", "output stream error: {err}");
        let _ = &err_queue;
    };

    macro_rules! build {
        ($t:ty) => {{
            let q = queue.clone();
            device
                .build_output_stream::<$t, _, _>(
                    config,
                    move |data: &mut [$t], _| q.fill(data),
                    err_fn,
                    None,
                )
                .map_err(|e| format!("build output stream: {e}"))?
        }};
    }
    let stream = match format {
        cpal::SampleFormat::I16 => build!(i16),
        cpal::SampleFormat::U16 => build!(u16),
        cpal::SampleFormat::F32 => build!(f32),
        cpal::SampleFormat::F64 => build!(f64),
        cpal::SampleFormat::I32 => build!(i32),
        cpal::SampleFormat::I8 => build!(i8),
        cpal::SampleFormat::U8 => build!(u8),
        other => return Err(format!("unsupported sample format {other:?}")),
    };
    stream
        .play()
        .map_err(|e| format!("start output stream: {e}"))?;
    log::info!(
        target: "kairo::audio",
        "audio output: {device_name} ({sample_rate} Hz, {channels} ch, {format:?})"
    );
    Ok((
        CpalSink {
            queue,
            _stream: stream,
        },
        format!("cpal · {device_name}"),
    ))
}

/// A silent sink that can be used when audio output is disabled.
pub fn null_output() -> (Box<dyn AudioSink>, String) {
    (Box::new(NullAudioSink::default()), "null".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_drains_and_zero_fills() {
        let q = PcmQueue::new(48000, 2);
        q.push(&[100, -100, 200, -200]);
        let mut out = [0i16; 6];
        q.fill(&mut out);
        assert_eq!(out, [100, -100, 200, -200, 0, 0]);
    }

    #[test]
    fn queue_drops_oldest_on_overflow() {
        let q = PcmQueue::new(1000, 1); // max = 1500 samples
        let data: Vec<i16> = (0..2000).collect();
        q.push(&data);
        let mut out = vec![0i16; 1500];
        q.fill(&mut out);
        assert_eq!(out[0], 500);
        assert_eq!(out[1499], 1999);
    }

    #[test]
    fn null_output_is_reported_as_null() {
        let (mut sink, name) = null_output();
        sink.write(&[1, 2, 3, 4], 48000, 2);
        assert_eq!(name, "null");
    }
}
