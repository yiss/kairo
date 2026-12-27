//! Opus audio decoding for Remote Play streams.
//!
//! The console sends 48 kHz stereo Opus packets, one per audio unit (10 ms
//! frames, 480 samples per channel, in the common case). [`AudioDecoder`]
//! wraps the pure-Rust `opus1` decoder (a port of libopus) and returns
//! interleaved 16-bit PCM. [`AudioSink`] is the small interface an audio
//! output backend implements (a null sink for tests/headless runs is
//! provided; `cpal`/PipeWire/WASAPI/CoreAudio backends plug in here).

use kairo_core::Error;

/// Maximum Opus packet duration in milliseconds (120 ms per RFC 6716).
const OPUS_MAX_PACKET_MS: usize = 120;

/// Opus decoder producing interleaved `i16` PCM.
pub struct AudioDecoder {
    inner: opus1::OpusDecoder,
    channels: u16,
    sample_rate: u32,
}

impl AudioDecoder {
    /// Create a decoder for `channels` (1 or 2) at `sample_rate` Hz
    /// (the console uses 48000).
    pub fn new(sample_rate: u32, channels: u8) -> Result<Self, Error> {
        let rate = match sample_rate {
            8000 => opus1::SampleRate::Hz8000,
            12000 => opus1::SampleRate::Hz12000,
            16000 => opus1::SampleRate::Hz16000,
            24000 => opus1::SampleRate::Hz24000,
            48000 => opus1::SampleRate::Hz48000,
            _ => {
                return Err(Error::NotSupported(format!(
                    "Opus sample rate {sample_rate}"
                )));
            }
        };
        let ch = match channels {
            1 => opus1::Channels::Mono,
            2 => opus1::Channels::Stereo,
            _ => {
                return Err(Error::NotSupported(format!(
                    "Opus channel count {channels}"
                )));
            }
        };
        let inner = opus1::OpusDecoder::new(rate, ch).map_err(|_| Error::Unknown)?;
        Ok(Self {
            inner,
            channels: channels as u16,
            sample_rate,
        })
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Maximum number of samples per channel in one packet (120 ms).
    pub fn max_samples_per_channel(&self) -> usize {
        self.sample_rate as usize / 1000 * OPUS_MAX_PACKET_MS
    }

    /// Decode one Opus packet into `out` (interleaved i16). `out` must hold
    /// at least `max_samples_per_channel() * channels` samples. Returns the
    /// number of samples per channel written.
    pub fn decode(&mut self, packet: &[u8], out: &mut [i16]) -> Result<usize, Error> {
        let max = self.max_samples_per_channel();
        if out.len() < max * self.channels as usize {
            return Err(Error::BufferTooSmall);
        }
        self.inner
            .decode_i16(packet, max, out)
            .map_err(|_| Error::InvalidData)
    }

    /// Decode a packet into a freshly allocated interleaved PCM buffer.
    pub fn decode_vec(&mut self, packet: &[u8]) -> Result<Vec<i16>, Error> {
        let mut out = vec![0i16; self.max_samples_per_channel() * self.channels as usize];
        let n = self.decode(packet, &mut out)?;
        out.truncate(n * self.channels as usize);
        Ok(out)
    }

    /// Conceal a lost frame (packet-loss concealment): pass an empty packet
    /// to Opus, which extrapolates from the previous audio.
    pub fn conceal(&mut self, out: &mut [i16]) -> Result<usize, Error> {
        self.decode(&[], out)
    }
}

/// Destination for decoded PCM. Output backends (audio devices) implement
/// this trait; [`NullAudioSink`] is useful for tests and headless runs.
pub trait AudioSink: Send {
    /// Accept interleaved 16-bit samples at `sample_rate` / `channels`.
    fn write(&mut self, samples: &[i16], sample_rate: u32, channels: u16);
}

/// A sink that accepts and discards audio while counting it.
#[derive(Debug, Default)]
pub struct NullAudioSink {
    pub samples: u64,
    pub frames: u64,
}

impl AudioSink for NullAudioSink {
    fn write(&mut self, samples: &[i16], _sample_rate: u32, _channels: u16) {
        self.samples += samples.len() as u64;
        self.frames += 1;
    }
}

/// Encode a sine tone as Opus packets (used by the mock console and tests).
///
/// Returns `frames` packets, each `samples_per_frame` samples per channel
/// long (e.g. 480 = 10 ms at 48 kHz).
pub fn encode_test_tone(
    freq_hz: f32,
    frames: usize,
    samples_per_frame: usize,
    channels: u8,
) -> Result<Vec<Vec<u8>>, Error> {
    let ch = match channels {
        1 => opus1::Channels::Mono,
        2 => opus1::Channels::Stereo,
        _ => {
            return Err(Error::NotSupported(format!(
                "Opus channel count {channels}"
            )));
        }
    };
    let mut encoder =
        opus1::OpusEncoder::new(opus1::SampleRate::Hz48000, ch, opus1::Application::Audio)
            .map_err(|_| Error::Unknown)?;
    let mut out = Vec::with_capacity(frames);
    let mut buf = vec![0u8; 4000];
    let mut phase = 0.0f32;
    let step = std::f32::consts::TAU * freq_hz / 48000.0;
    for _ in 0..frames {
        let mut pcm = Vec::with_capacity(samples_per_frame * channels as usize);
        for i in 0..samples_per_frame {
            let s = (phase + step * i as f32).sin();
            let l = (s * 6000.0) as i16;
            if channels == 1 {
                pcm.push(l);
            } else {
                let r = ((phase + step * i as f32 + 0.35).sin() * 6000.0) as i16;
                pcm.push(l);
                pcm.push(r);
            }
        }
        phase += step * samples_per_frame as f32;
        let n = encoder
            .encode_i16(&pcm, samples_per_frame, &mut buf)
            .map_err(|_| Error::Unknown)?;
        out.push(buf[..n].to_vec());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_decode_tone_roundtrip() {
        let packets = encode_test_tone(440.0, 3, 480, 2).expect("encode tone");
        assert_eq!(packets.len(), 3);
        for p in &packets {
            assert!(
                !p.is_empty() && p.len() < 256,
                "unexpected Opus packet size {}",
                p.len()
            );
        }
        let mut dec = AudioDecoder::new(48000, 2).expect("decoder");
        assert_eq!(dec.channels(), 2);
        assert_eq!(dec.max_samples_per_channel(), 5760);
        let mut total = 0usize;
        let mut peak = 0i16;
        for p in &packets {
            let pcm = dec.decode_vec(p).expect("decode");
            assert_eq!(pcm.len() % 2, 0);
            assert!(pcm.len() >= 480 * 2, "too few samples: {}", pcm.len());
            total += pcm.len() / 2;
            peak = peak.max(pcm.iter().map(|s| s.abs()).max().unwrap_or(0));
        }
        assert!(total >= 3 * 480, "decoded {total} samples per channel");
        assert!(peak > 1000, "tone should be audible, peak {peak}");
    }

    #[test]
    fn concealment_produces_samples() {
        let packets = encode_test_tone(330.0, 2, 480, 2).unwrap();
        let mut dec = AudioDecoder::new(48000, 2).unwrap();
        dec.decode_vec(&packets[0]).unwrap();
        dec.decode_vec(&packets[1]).unwrap();
        let mut out = vec![0i16; dec.max_samples_per_channel() * 2];
        let n = dec.conceal(&mut out).expect("PLC");
        assert!(n > 0);
    }

    #[test]
    fn null_sink_counts() {
        let mut sink = NullAudioSink::default();
        sink.write(&[1, 2, 3, 4], 48000, 2);
        assert_eq!(sink.samples, 4);
        assert_eq!(sink.frames, 1);
    }

    #[test]
    fn rejects_bad_configuration() {
        assert!(AudioDecoder::new(44100, 2).is_err());
        assert!(AudioDecoder::new(48000, 3).is_err());
        let mut dec = AudioDecoder::new(48000, 2).unwrap();
        let mut small = [0i16; 8];
        assert_eq!(
            dec.decode(&[0u8; 4], &mut small),
            Err(Error::BufferTooSmall)
        );
    }
}
