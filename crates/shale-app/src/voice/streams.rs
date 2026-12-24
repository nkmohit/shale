//! Microphone and speaker streams for macOS and Windows, built on `cpal`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample, StreamConfig};
use tokio_util::sync::CancellationToken;

use super::clip::CaptureBuffer;
use super::{AudioClip, AudioError, MAX_RECORDING, Recording, STOP_POLL_INTERVAL};

/// Time left for the device to drain its own buffer after the last sample.
const OUTPUT_DRAIN: Duration = Duration::from_millis(250);

/// Slack added to a clip's length before playback is treated as stalled.
const PLAYBACK_STALL_SLACK: Duration = Duration::from_secs(10);

/// First fatal stream error, shared with the device callback.
type StreamFailure = Arc<Mutex<Option<String>>>;

fn describe(action: &str, err: &cpal::Error) -> AudioError {
    AudioError::new(match err.kind() {
        ErrorKind::PermissionDenied => format!(
            "{action}: access was denied. Allow Shale in your system's microphone privacy settings."
        ),
        _ => format!("{action}: {err}"),
    })
}

/// Stores fatal stream errors and logs the ones the stream survives.
fn failure_recorder(failure: &StreamFailure) -> impl FnMut(cpal::Error) + Send + 'static {
    let failure = Arc::clone(failure);
    move |err| match err.kind() {
        ErrorKind::DeviceChanged | ErrorKind::Xrun | ErrorKind::RealtimeDenied => {
            tracing::debug!(error = %err, "recoverable audio stream event");
        }
        _ => {
            failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| err.to_string());
        }
    }
}

fn check_failure(failure: &StreamFailure, action: &str) -> Result<(), AudioError> {
    match &*failure.lock().unwrap_or_else(PoisonError::into_inner) {
        Some(message) => Err(AudioError::new(format!("{action}: {message}"))),
        None => Ok(()),
    }
}

/// See [`super::AudioBackend::record`].
pub(super) fn record(
    stop: &CancellationToken,
    on_started: &mut dyn FnMut(),
) -> Result<Recording, AudioError> {
    const ACTION: &str = "Could not record from the microphone";
    let device = cpal::default_host()
        .default_input_device()
        .ok_or_else(|| AudioError::new("No microphone was found."))?;
    let supported = device
        .default_input_config()
        .map_err(|err| describe(ACTION, &err))?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let buffer = Arc::new(Mutex::new(CaptureBuffer::new(
        config.channels,
        config.sample_rate,
        MAX_RECORDING,
    )));
    let failure = StreamFailure::default();

    let stream = match format {
        SampleFormat::F32 => input_stream::<f32>(&device, config, &buffer, &failure),
        SampleFormat::I16 => input_stream::<i16>(&device, config, &buffer, &failure),
        SampleFormat::I32 => input_stream::<i32>(&device, config, &buffer, &failure),
        SampleFormat::U8 => input_stream::<u8>(&device, config, &buffer, &failure),
        other => {
            return Err(AudioError::new(format!(
                "The microphone uses an unsupported sample format ({other})."
            )));
        }
    }
    .map_err(|err| describe(ACTION, &err))?;
    stream.play().map_err(|err| describe(ACTION, &err))?;
    on_started();

    let mut cut_short = None;
    while !stop.is_cancelled() {
        std::thread::sleep(STOP_POLL_INTERVAL);
        if let Err(err) = check_failure(&failure, ACTION) {
            // An unplugged microphone must not cost the user what they said.
            cut_short = Some(err);
            break;
        }
        if buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_full()
        {
            break;
        }
    }
    drop(stream);
    let clip = buffer.lock().unwrap_or_else(PoisonError::into_inner).take();
    match cut_short {
        Some(err) => Recording::cut_short(clip, err),
        None => Ok(Recording::complete(clip)),
    }
}

fn input_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    buffer: &Arc<Mutex<CaptureBuffer>>,
    failure: &StreamFailure,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let buffer = Arc::clone(buffer);
    device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            buffer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(data.iter().map(|sample| f32::from_sample(*sample)));
        },
        failure_recorder(failure),
        None,
    )
}

/// See [`super::AudioBackend::play`].
pub(super) fn play(clip: &AudioClip, stop: &CancellationToken) -> Result<(), AudioError> {
    const ACTION: &str = "Could not play audio";
    if clip.samples.is_empty() {
        return Ok(());
    }
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| AudioError::new("No audio output device was found."))?;
    let supported = device
        .default_output_config()
        .map_err(|err| describe(ACTION, &err))?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let source = Resampler::new(clip, config.sample_rate);
    let finished = Arc::new(AtomicBool::new(false));
    let failure = StreamFailure::default();

    let stream = match format {
        SampleFormat::F32 => output_stream::<f32>(&device, config, source, &finished, &failure),
        SampleFormat::I16 => output_stream::<i16>(&device, config, source, &finished, &failure),
        SampleFormat::I32 => output_stream::<i32>(&device, config, source, &finished, &failure),
        SampleFormat::U8 => output_stream::<u8>(&device, config, source, &finished, &failure),
        other => {
            return Err(AudioError::new(format!(
                "The audio output uses an unsupported sample format ({other})."
            )));
        }
    }
    .map_err(|err| describe(ACTION, &err))?;
    stream.play().map_err(|err| describe(ACTION, &err))?;

    let deadline = Instant::now() + clip.duration() + PLAYBACK_STALL_SLACK;
    while !stop.is_cancelled() {
        std::thread::sleep(STOP_POLL_INTERVAL);
        check_failure(&failure, ACTION)?;
        if finished.load(Ordering::Acquire) {
            std::thread::sleep(OUTPUT_DRAIN);
            break;
        }
        if Instant::now() > deadline {
            return Err(AudioError::new("The audio output stopped responding."));
        }
    }
    Ok(())
}

fn output_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut source: Resampler,
    finished: &Arc<AtomicBool>,
    failure: &StreamFailure,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let finished = Arc::clone(finished);
    let channels = usize::from(config.channels.max(1));
    device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            for frame in data.chunks_mut(channels) {
                let sample = source.next().unwrap_or_else(|| {
                    finished.store(true, Ordering::Release);
                    0.0
                });
                frame.fill(T::from_sample(sample));
            }
        },
        failure_recorder(failure),
        None,
    )
}

/// Linear-interpolation resampler from a clip to the device rate.
struct Resampler {
    samples: Vec<i16>,
    /// Clip samples advanced per output sample.
    step: f64,
    position: f64,
}

impl Resampler {
    fn new(clip: &AudioClip, output_rate: u32) -> Self {
        Self {
            samples: clip.samples.clone(),
            step: f64::from(clip.sample_rate) / f64::from(output_rate.max(1)),
            position: 0.0,
        }
    }
}

impl Iterator for Resampler {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let index = self.position as usize;
        let current = f64::from(*self.samples.get(index)?);
        let following = self
            .samples
            .get(index + 1)
            .map_or(current, |sample| f64::from(*sample));
        let value = current + (following - current) * self.position.fract();
        self.position += self.step;
        Some((value / 32_768.0) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_interpolates_and_ends_with_the_clip() {
        let clip = AudioClip {
            sample_rate: 24_000,
            samples: vec![0, 16_384, 0],
        };
        let doubled: Vec<f32> = Resampler::new(&clip, 48_000).collect();
        assert_eq!(doubled, [0.0, 0.25, 0.5, 0.25, 0.0, 0.0]);
        let halved: Vec<f32> = Resampler::new(&clip, 12_000).collect();
        assert_eq!(halved, [0.0, 0.0]);
    }
}
