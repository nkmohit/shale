//! Mono PCM clips, WAV encoding and decoding, and capture downsampling.

use std::fmt;
use std::time::Duration;

/// Sample rate used for dictation. Whisper models work at 16 kHz internally, and
/// a stock whisper.cpp server accepts nothing else.
pub const DICTATION_SAMPLE_RATE: u32 = 16_000;

/// Size of the canonical PCM WAV header written by [`AudioClip::to_wav`].
const WAV_HEADER_BYTES: usize = 44;

/// Mono 16-bit PCM audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioClip {
    /// Samples per second.
    pub sample_rate: u32,
    /// Signed 16-bit samples of a single channel.
    pub samples: Vec<i16>,
}

/// Reason a WAV payload could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavError {
    /// The payload is not a RIFF/WAVE file or its chunks are malformed.
    NotWav,
    /// The encoding is neither 16-bit PCM nor 32-bit float.
    UnsupportedEncoding,
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotWav => "the speech endpoint did not return WAV audio",
            Self::UnsupportedEncoding => {
                "the speech endpoint returned WAV audio that is neither 16-bit PCM nor 32-bit float"
            }
        })
    }
}

impl std::error::Error for WavError {}

impl AudioClip {
    /// Playing time of the clip.
    #[must_use]
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.samples.len() as f64 / f64::from(self.sample_rate.max(1)))
    }

    /// Returns `true` when every sample is exactly zero. Real microphones always
    /// have a noise floor, so this means the system muted or withheld the input.
    #[must_use]
    pub fn is_digital_silence(&self) -> bool {
        self.samples.iter().all(|sample| *sample == 0)
    }

    /// Encodes the clip as a mono 16-bit PCM WAV file.
    #[must_use]
    pub fn to_wav(&self) -> Vec<u8> {
        let data_bytes = self.samples.len() * 2;
        let data_len = u32::try_from(data_bytes).unwrap_or(u32::MAX);
        let mut wav = Vec::with_capacity(WAV_HEADER_BYTES + data_bytes);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&data_len.saturating_add(36).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1_u16.to_le_bytes()); // mono
        wav.extend_from_slice(&self.sample_rate.to_le_bytes());
        wav.extend_from_slice(&self.sample_rate.saturating_mul(2).to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes()); // bytes per frame
        wav.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for sample in &self.samples {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        wav
    }

    /// Decodes a 16-bit PCM or 32-bit float WAV file, mixing channels to mono.
    ///
    /// Servers that stream WAV cannot know the final length and write a
    /// placeholder (`0` or `0xFFFFFFFF`), so the data chunk is clamped to the
    /// bytes that actually arrived.
    ///
    /// # Errors
    /// Returns [`WavError`] when `bytes` is not a WAV file or uses another codec.
    pub fn from_wav(bytes: &[u8]) -> Result<Self, WavError> {
        if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
            return Err(WavError::NotWav);
        }
        let mut format: Option<WavFormat> = None;
        let mut rest = &bytes[12..];
        while rest.len() >= 8 {
            let id = &rest[..4];
            let declared = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
            let body = &rest[8..];
            if id == b"data" {
                let format = format.ok_or(WavError::NotWav)?;
                let length = if declared == 0 {
                    body.len()
                } else {
                    declared.min(body.len())
                };
                return format.decode(&body[..length]);
            }
            if id == b"fmt " {
                let chunk = body.get(..declared).ok_or(WavError::NotWav)?;
                format = Some(WavFormat::parse(chunk)?);
            }
            // Chunks are padded to an even length.
            let next = declared.saturating_add(declared % 2);
            rest = body.get(next..).unwrap_or_default();
        }
        Err(WavError::NotWav)
    }
}

/// The subset of the WAV `fmt ` chunk needed for decoding.
#[derive(Clone, Copy)]
struct WavFormat {
    channels: usize,
    sample_rate: u32,
    is_float: bool,
}

impl WavFormat {
    fn parse(chunk: &[u8]) -> Result<Self, WavError> {
        const PCM: u16 = 1;
        const IEEE_FLOAT: u16 = 3;
        const EXTENSIBLE: u16 = 0xFFFE;

        if chunk.len() < 16 {
            return Err(WavError::NotWav);
        }
        let read_u16 = |at: usize| u16::from_le_bytes([chunk[at], chunk[at + 1]]);
        let mut encoding = read_u16(0);
        if encoding == EXTENSIBLE && chunk.len() >= 26 {
            // The real encoding is the first field of the sub-format GUID.
            encoding = read_u16(24);
        }
        let channels = usize::from(read_u16(2));
        let sample_rate = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if channels == 0 || sample_rate == 0 {
            return Err(WavError::NotWav);
        }
        let is_float = match (encoding, read_u16(14)) {
            (PCM, 16) => false,
            (IEEE_FLOAT, 32) => true,
            _ => return Err(WavError::UnsupportedEncoding),
        };
        Ok(Self {
            channels,
            sample_rate,
            is_float,
        })
    }

    fn decode(self, data: &[u8]) -> Result<AudioClip, WavError> {
        let bytes_per_sample = if self.is_float { 4 } else { 2 };
        let samples = data
            .chunks_exact(bytes_per_sample * self.channels)
            .map(|frame| {
                let sum: f32 = frame
                    .chunks_exact(bytes_per_sample)
                    .map(|raw| {
                        if self.is_float {
                            f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])
                        } else {
                            f32::from(i16::from_le_bytes([raw[0], raw[1]])) / 32_768.0
                        }
                    })
                    .sum();
                to_i16(sum / self.channels as f32)
            })
            .collect();
        Ok(AudioClip {
            sample_rate: self.sample_rate,
            samples,
        })
    }
}

/// Converts a `-1.0..=1.0` sample to 16-bit PCM, clipping anything louder.
fn to_i16(sample: f32) -> i16 {
    // `as` saturates and maps NaN to zero.
    (sample * 32_768.0).round() as i16
}

/// Streaming mono mixer and downsampler for microphone input.
///
/// Each output sample is the average of the input it covers. That is a gentle
/// low-pass filter, which is enough to keep speech intelligible to a recognizer
/// and lets long recordings be stored at 16 kHz instead of the device rate.
#[cfg_attr(
    not(all(
        feature = "native-audio",
        any(target_os = "macos", target_os = "windows")
    )),
    allow(dead_code)
)]
#[derive(Debug)]
pub(super) struct CaptureBuffer {
    channels: usize,
    /// Input frames per output sample. At least `1.0`.
    ratio: f64,
    output_rate: u32,
    max_samples: usize,
    sum: f64,
    covered: f64,
    samples: Vec<i16>,
}

#[cfg_attr(
    not(all(
        feature = "native-audio",
        any(target_os = "macos", target_os = "windows")
    )),
    allow(dead_code)
)]
impl CaptureBuffer {
    /// Creates a buffer for interleaved input that keeps at most `max_duration`.
    /// Input already at or below 16 kHz keeps its own rate.
    pub(super) fn new(channels: u16, input_rate: u32, max_duration: Duration) -> Self {
        let output_rate = input_rate.clamp(1, DICTATION_SAMPLE_RATE);
        Self {
            channels: usize::from(channels.max(1)),
            ratio: f64::from(input_rate.max(1)) / f64::from(output_rate),
            output_rate,
            max_samples: (max_duration.as_secs_f64() * f64::from(output_rate)) as usize,
            sum: 0.0,
            covered: 0.0,
            // One minute up front keeps reallocation out of most recordings.
            samples: Vec::with_capacity(output_rate as usize * 60),
        }
    }

    /// Appends interleaved `-1.0..=1.0` samples.
    pub(super) fn push(&mut self, interleaved: impl Iterator<Item = f32>) {
        let mut frame_sum = 0.0;
        let mut frame_len = 0;
        for sample in interleaved {
            frame_sum += f64::from(sample);
            frame_len += 1;
            if frame_len == self.channels {
                self.push_frame(frame_sum / self.channels as f64);
                frame_sum = 0.0;
                frame_len = 0;
            }
        }
    }

    fn push_frame(&mut self, value: f64) {
        // An input frame can straddle two outputs; split its weight between them.
        let room = self.ratio - self.covered;
        if room > 1.0 {
            self.sum += value;
            self.covered += 1.0;
            return;
        }
        self.sum += value * room;
        if !self.is_full() {
            self.samples.push(to_i16((self.sum / self.ratio) as f32));
        }
        self.covered = 1.0 - room;
        self.sum = value * self.covered;
    }

    /// Returns `true` once the maximum duration has been captured.
    pub(super) fn is_full(&self) -> bool {
        self.samples.len() >= self.max_samples
    }

    /// Takes everything captured so far.
    pub(super) fn take(&mut self) -> AudioClip {
        AudioClip {
            sample_rate: self.output_rate,
            samples: std::mem::take(&mut self.samples),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_round_trips_and_has_a_canonical_header() {
        let clip = AudioClip {
            sample_rate: 16_000,
            samples: vec![0, 1, -1, i16::MAX, i16::MIN],
        };
        let wav = clip.to_wav();
        assert_eq!(wav.len(), WAV_HEADER_BYTES + 10);
        assert_eq!(&wav[4..8], &46_u32.to_le_bytes());
        assert_eq!(AudioClip::from_wav(&wav), Ok(clip));
    }

    #[test]
    fn wav_decoder_accepts_streamed_lengths_extra_chunks_stereo_and_float() {
        let clip = AudioClip {
            sample_rate: 24_000,
            samples: vec![100, 200, 300],
        };
        for placeholder in [0_u32, u32::MAX] {
            let mut wav = clip.to_wav();
            wav[40..44].copy_from_slice(&placeholder.to_le_bytes());
            assert_eq!(AudioClip::from_wav(&wav).as_ref(), Ok(&clip));
        }

        // An odd-sized chunk before `data` is skipped together with its padding.
        let mut wav = clip.to_wav();
        wav.splice(36..36, *b"LIST\x03\0\0\0abc\0");
        assert_eq!(AudioClip::from_wav(&wav).as_ref(), Ok(&clip));

        let mut stereo = AudioClip {
            sample_rate: 8_000,
            samples: vec![100, 300, -50, 50],
        }
        .to_wav();
        stereo[22] = 2;
        assert_eq!(
            AudioClip::from_wav(&stereo).expect("stereo").samples,
            [200, 0]
        );

        let mut float = AudioClip {
            sample_rate: 8_000,
            samples: vec![0; 4],
        }
        .to_wav();
        float[20] = 3;
        float[34] = 32;
        float[44..48].copy_from_slice(&0.5_f32.to_le_bytes());
        float[48..52].copy_from_slice(&2.0_f32.to_le_bytes());
        assert_eq!(
            AudioClip::from_wav(&float).expect("float").samples,
            [16_384, i16::MAX]
        );
    }

    #[test]
    fn wav_decoder_rejects_other_payloads_without_panicking() {
        assert_eq!(AudioClip::from_wav(b"ID3\x04mp3"), Err(WavError::NotWav));
        let wav = AudioClip {
            sample_rate: 8_000,
            samples: vec![1, 2],
        }
        .to_wav();
        for cut in 0..WAV_HEADER_BYTES {
            assert!(AudioClip::from_wav(&wav[..cut]).is_err(), "cut at {cut}");
        }
        let mut eight_bit = wav;
        eight_bit[34] = 8;
        assert_eq!(
            AudioClip::from_wav(&eight_bit),
            Err(WavError::UnsupportedEncoding)
        );
    }

    #[test]
    fn capture_downmixes_and_downsamples_to_sixteen_kilohertz() {
        let mut buffer = CaptureBuffer::new(2, 48_000, Duration::from_secs(10));
        // One second of stereo whose channels average to 0.25, in odd-sized parts.
        let frames: Vec<f32> = std::iter::repeat_n([0.5_f32, 0.0], 48_000)
            .flatten()
            .collect();
        for part in frames.chunks(962) {
            buffer.push(part.iter().copied());
        }
        let clip = buffer.take();
        assert_eq!(clip.sample_rate, DICTATION_SAMPLE_RATE);
        assert_eq!(clip.samples.len(), 16_000);
        assert!(clip.samples.iter().all(|s| *s == 8_192));
    }

    #[test]
    fn capture_handles_fractional_ratios_low_rates_and_the_length_cap() {
        let mut buffer = CaptureBuffer::new(1, 44_100, Duration::from_secs(10));
        buffer.push(std::iter::repeat_n(0.5, 44_100));
        let clip = buffer.take();
        assert!((15_999..=16_000).contains(&clip.samples.len()));
        assert!(clip.samples.iter().all(|s| (16_383..=16_385).contains(s)));

        let mut buffer = CaptureBuffer::new(1, 8_000, Duration::from_millis(1));
        buffer.push([0.5, -0.5].into_iter().cycle().take(20));
        assert!(buffer.is_full());
        let clip = buffer.take();
        assert_eq!(clip.sample_rate, 8_000);
        assert_eq!(clip.samples[..2], [16_384, -16_384]);
        assert_eq!(clip.samples.len(), 8);
    }

    #[test]
    fn digital_silence_is_only_exact_zeroes() {
        let mut clip = AudioClip {
            sample_rate: 16_000,
            samples: vec![0; 1_600],
        };
        assert!(clip.is_digital_silence());
        assert_eq!(clip.duration(), Duration::from_millis(100));
        clip.samples[7] = 1;
        assert!(!clip.is_digital_silence());
    }
}
