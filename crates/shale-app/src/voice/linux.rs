//! Linux audio through the command-line clients desktop distributions ship.
//!
//! `parecord`/`paplay` talk to PulseAudio and PipeWire, `arecord`/`aplay` cover
//! ALSA-only systems, and `spd-say` is the speech-dispatcher client used by
//! screen readers. Audio moves over pipes and never touches the disk.

use std::io::{self, Read as _, Write as _};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use tokio_util::sync::CancellationToken;

use super::{
    AudioBackend, AudioClip, AudioError, DICTATION_SAMPLE_RATE, MAX_RECORDING, Recording,
    STOP_POLL_INTERVAL,
};

/// A program and its arguments.
type CommandLine = Vec<String>;

/// Audio backend that drives external programs. The first installed candidate
/// of each list is used.
#[derive(Debug)]
pub(super) struct CommandAudioBackend {
    recorders: Vec<CommandLine>,
    /// Players receive the sample rate in place of `{rate}`.
    players: Vec<CommandLine>,
    /// The text is appended as the final argument.
    speaker: CommandLine,
    /// Silences speech already queued in the speech-dispatcher daemon, which
    /// keeps talking after its client exits.
    speech_cancel: CommandLine,
}

fn command_line(parts: &[&str]) -> CommandLine {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

impl Default for CommandAudioBackend {
    fn default() -> Self {
        let record_rate = format!("--rate={DICTATION_SAMPLE_RATE}");
        let alsa_rate = DICTATION_SAMPLE_RATE.to_string();
        Self {
            recorders: vec![
                command_line(&[
                    "parecord",
                    "--raw",
                    "--format=s16le",
                    "--channels=1",
                    &record_rate,
                    // Without this PipeWire delivers audio only in complete blocks
                    // of 2 seconds, and stopping would lose the unfinished one.
                    "--latency-msec=30",
                ]),
                command_line(&[
                    "arecord", "-q", "-t", "raw", "-f", "S16_LE", "-c", "1", "-r", &alsa_rate,
                ]),
            ],
            players: vec![
                command_line(&[
                    "paplay",
                    "--raw",
                    "--format=s16le",
                    "--channels=1",
                    "--rate={rate}",
                ]),
                command_line(&[
                    "aplay", "-q", "-t", "raw", "-f", "S16_LE", "-c", "1", "-r", "{rate}",
                ]),
            ],
            speaker: command_line(&["spd-say", "--wait", "--"]),
            speech_cancel: command_line(&["spd-say", "--cancel"]),
        }
    }
}

/// Kills and reaps the child on every exit path.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the first candidate that is installed, or `None` when none is.
fn spawn_first(
    candidates: &[CommandLine],
    configure: impl Fn(&mut Command),
) -> Result<Option<ChildGuard>, AudioError> {
    for candidate in candidates {
        let Some((program, args)) = candidate.split_first() else {
            continue;
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure(&mut command);
        match command.spawn() {
            Ok(child) => return Ok(Some(ChildGuard(child))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(AudioError::new(format!("Could not start {program}: {err}"))),
        }
    }
    Ok(None)
}

/// Waits for `child`, returning `false` when `stop` fired first.
fn wait_unless_stopped(
    child: &mut ChildGuard,
    stop: &CancellationToken,
    failure: &str,
) -> Result<bool, AudioError> {
    loop {
        if stop.is_cancelled() {
            return Ok(false);
        }
        match child.0.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(true),
            Ok(Some(status)) => return Err(AudioError::new(format!("{failure} ({status})."))),
            Ok(None) => std::thread::sleep(STOP_POLL_INTERVAL),
            Err(err) => return Err(AudioError::new(format!("{failure}: {err}"))),
        }
    }
}

impl AudioBackend for CommandAudioBackend {
    fn record(
        &self,
        stop: &CancellationToken,
        on_started: &mut dyn FnMut(),
    ) -> Result<Recording, AudioError> {
        let mut child = spawn_first(&self.recorders, |command| {
            command.stdout(Stdio::piped());
        })?
        .ok_or_else(|| {
            AudioError::new(
                "Dictation needs parecord (pulseaudio-utils) or arecord (alsa-utils). Install one and try again.",
            )
        })?;
        let mut stdout = child
            .0
            .stdout
            .take()
            .ok_or_else(|| AudioError::new("The recorder has no output."))?;
        on_started();

        // Reads block, so they run on their own thread; killing the recorder
        // closes the pipe and ends it.
        let max_bytes = MAX_RECORDING.as_secs() * u64::from(DICTATION_SAMPLE_RATE) * 2;
        let reader = std::thread::Builder::new()
            .name("shale-dictation".into())
            .spawn(move || {
                let mut pcm = Vec::new();
                let _ = stdout.by_ref().take(max_bytes).read_to_end(&mut pcm);
                pcm
            })
            .map_err(|err| AudioError::new(format!("Could not start recording: {err}")))?;

        let started = Instant::now();
        let mut early_exit = None;
        while !stop.is_cancelled() && started.elapsed() < MAX_RECORDING {
            if let Ok(Some(status)) = child.0.try_wait() {
                early_exit = Some(status);
                break;
            }
            std::thread::sleep(STOP_POLL_INTERVAL);
        }
        drop(child);
        let pcm = reader
            .join()
            .map_err(|_| AudioError::new("The recording thread failed."))?;
        // The reader stops at the limit, which also ends the recorder.
        let reached_limit = pcm.len() as u64 >= max_bytes;
        let clip = AudioClip {
            sample_rate: DICTATION_SAMPLE_RATE,
            samples: pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|raw| i16::from_le_bytes(*raw))
                .collect(),
        };
        match early_exit.filter(|_| !reached_limit) {
            Some(status) => {
                let problem = if clip.samples.is_empty() {
                    "could not be opened"
                } else {
                    "stopped working"
                };
                Recording::cut_short(
                    clip,
                    AudioError::new(format!(
                        "The microphone {problem} ({status}). Check your sound input settings."
                    )),
                )
            }
            None => Ok(Recording::complete(clip)),
        }
    }

    fn play(&self, clip: &AudioClip, stop: &CancellationToken) -> Result<(), AudioError> {
        let rate = clip.sample_rate.to_string();
        let players: Vec<CommandLine> = self
            .players
            .iter()
            .map(|line| {
                line.iter()
                    .map(|arg| arg.replace("{rate}", &rate))
                    .collect()
            })
            .collect();
        let mut child = spawn_first(&players, |command| {
            command.stdin(Stdio::piped());
        })?
        .ok_or_else(|| {
            AudioError::new(
                "Playback needs paplay (pulseaudio-utils) or aplay (alsa-utils). Install one and try again.",
            )
        })?;
        if let Some(mut stdin) = child.0.stdin.take() {
            let pcm: Vec<u8> = clip.samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            // Writes block at playback speed, so they get their own thread. It
            // ends with a broken pipe when the player is killed.
            std::thread::Builder::new()
                .name("shale-playback".into())
                .spawn(move || {
                    let _ = stdin.write_all(&pcm);
                })
                .map_err(|err| AudioError::new(format!("Could not start playback: {err}")))?;
        }
        wait_unless_stopped(&mut child, stop, "Audio playback failed").map(|_| ())
    }

    fn speak(&self, text: &str, stop: &CancellationToken) -> Result<(), AudioError> {
        let mut speaker = self.speaker.clone();
        speaker.push(text.to_owned());
        let mut child = spawn_first(&[speaker], |_| {})?.ok_or_else(|| {
            AudioError::new(
                "Reading aloud needs spd-say (speech-dispatcher). Install it, or choose a speech endpoint in Settings.",
            )
        })?;
        let finished = wait_unless_stopped(&mut child, stop, "Speech Dispatcher failed")?;
        if !finished
            && let Some(mut cancel) =
                spawn_first(std::slice::from_ref(&self.speech_cancel), |_| {})?
        {
            let _ = cancel.0.wait();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Backend whose programs are `/bin/sh` scripts, so nothing touches audio.
    fn scripted(recorder: &str, player: &str, speaker: &str) -> CommandAudioBackend {
        let missing = command_line(&["shale-test-program-that-does-not-exist"]);
        CommandAudioBackend {
            recorders: vec![missing.clone(), command_line(&["/bin/sh", "-c", recorder])],
            players: vec![missing, command_line(&["/bin/sh", "-c", player])],
            speaker: command_line(&["/bin/sh", "-c", speaker, "sh"]),
            speech_cancel: command_line(&["/bin/sh", "-c", "exit 0"]),
        }
    }

    fn stop_after(delay: Duration) -> CancellationToken {
        let stop = CancellationToken::new();
        let remote = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            remote.cancel();
        });
        stop
    }

    #[test]
    fn recording_falls_back_to_an_installed_program_and_keeps_audio_on_stop() {
        let backend = scripted("printf '\\001\\000\\377\\377'; exec sleep 30", "", "");
        let mut started = 0;
        let recording = backend
            .record(&stop_after(Duration::from_millis(400)), &mut || {
                started += 1
            })
            .expect("record");
        assert_eq!(recording.failure, None);
        let clip = recording.clip;
        assert_eq!(started, 1);
        assert_eq!(clip.samples, [1, -1]);
        assert_eq!(clip.sample_rate, DICTATION_SAMPLE_RATE);
    }

    #[test]
    fn a_microphone_that_disappears_keeps_what_was_recorded() {
        let backend = scripted("printf '\\001\\000\\377\\377'; exit 1", "", "");
        let recording = backend
            .record(&CancellationToken::new(), &mut || {})
            .expect("the captured audio survives");
        assert_eq!(recording.clip.samples, [1, -1]);
        let failure = recording.failure.expect("the failure is reported too");
        assert!(failure.to_string().contains("stopped working"), "{failure}");
    }

    #[test]
    fn parecord_asks_for_small_blocks_so_stopping_keeps_the_last_words() {
        let backend = CommandAudioBackend::default();
        let parecord = &backend.recorders[0];
        assert_eq!(parecord[0], "parecord");
        assert!(parecord.iter().any(|arg| arg == "--latency-msec=30"));
    }

    #[test]
    fn recorder_failure_and_missing_programs_are_reported() {
        let failing = scripted("exit 3", "", "");
        let err = failing
            .record(&CancellationToken::new(), &mut || {})
            .expect_err("failing recorder");
        assert!(err.to_string().contains("microphone"), "{err}");

        let missing = CommandAudioBackend {
            recorders: Vec::new(),
            players: Vec::new(),
            speaker: command_line(&["shale-test-program-that-does-not-exist"]),
            speech_cancel: Vec::new(),
        };
        let stop = CancellationToken::new();
        let err = missing.record(&stop, &mut || {}).expect_err("no recorder");
        assert!(err.to_string().contains("parecord"), "{err}");
        let err = missing.speak("hi", &stop).expect_err("no speaker");
        assert!(err.to_string().contains("speech-dispatcher"), "{err}");
    }

    #[test]
    fn playback_pipes_every_sample_and_passes_the_rate() {
        let clip = AudioClip {
            sample_rate: 24_000,
            samples: vec![7; 100_000],
        };
        let mut backend = scripted(
            "",
            "test \"$(wc -c)\" -eq 200000 && test \"$1\" = 24000",
            "",
        );
        backend.players[1].extend(command_line(&["sh", "{rate}"]));
        backend
            .play(&clip, &CancellationToken::new())
            .expect("player saw all samples and the rate");
    }

    #[test]
    fn speech_passes_text_as_one_argument_and_stops_promptly() {
        let text = "--flag \"quoted\" $(text)";
        let backend = scripted("", "", "test \"$1\" = '--flag \"quoted\" $(text)'");
        backend
            .speak(text, &CancellationToken::new())
            .expect("text is one untouched argument");

        let slow = scripted("", "", "exec sleep 30");
        let started = Instant::now();
        slow.speak("long", &stop_after(Duration::from_millis(100)))
            .expect("stopping is not an error");
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
