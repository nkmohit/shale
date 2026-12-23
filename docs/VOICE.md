# Voice: Dictation and Read-Aloud

Shale can turn speech into draft text and read messages aloud. Both are off the UI thread, and nothing is recorded or uploaded until you ask for it.

---

## Dictation

1. Open **Settings → General → Voice** and enter a transcription endpoint.
2. Press the microphone button in the composer, or `⌘⇧L` / `Ctrl+Shift+L`, and speak.
3. Press it again to transcribe, or `Esc` to discard the recording.

The transcript is inserted at the cursor of the draft. Shale never sends it for you.

While the microphone is on, the window's title bar shows a red microphone sign in every view. A recording belongs to the window and chat you started it in: closing the window, opening another chat or quitting Shale closes the microphone and discards the audio.

One recording can last up to 10 minutes. If that limit is reached or the microphone is disconnected, Shale keeps what was recorded and tells you. Press the microphone button to transcribe it, or `Esc` to discard it. Nothing is uploaded until you do. The same happens when the transcription fails. If the endpoint was changed or removed after you started, or a change of the voice settings could not be saved, Shale sends nothing and asks first.

Only one dictation can be open at a time. Finish or discard it before you start one in another window. The microphone sign is only in the window that is recording, and recording continues while that window is minimized or covered.

| Endpoint | Base URL | Model |
| --- | --- | --- |
| OpenAI | `https://api.openai.com/v1` | `whisper-1`, `gpt-4o-mini-transcribe` |
| Groq | `https://api.groq.com/openai/v1` | `whisper-large-v3-turbo` |
| Local whisper.cpp | `http://127.0.0.1:8080/v1` | any (the server uses the model it was started with) |

- Recordings are sent to `{base}/audio/transcriptions` as 16 kHz mono WAV, kept only in memory, and dropped afterwards.
- The API key comes from the provider in **Settings → Providers** that has the same base URL. A local server needs none.
- **Find transcription models** lists the endpoint's speech models. They never appear in the chat model picker.
- whisper.cpp serves `/inference` by default. Start it with the OpenAI path: `whisper-server -m ggml-base.en.bin --inference-path /v1/audio/transcriptions`.

### Local presets

While **Local Private**, or any other preset whose provider is Ollama or LM Studio, is active, dictation and read-aloud use only endpoints on this computer or your local network. With a hosted endpoint, Shale sends nothing and tells you what to set up. This follows the active preset, also when you picked another chat model after choosing it. If you choose such a preset while a recording is being uploaded to an endpoint, Shale stops the upload, keeps the recording and asks. System voices keep working.

### Microphone access

- **macOS** asks for permission on first use. If you declined, allow Shale in **System Settings → Privacy & Security → Microphone**.
- **Windows** uses **Settings → Privacy & security → Microphone** (desktop apps).
- **Linux** records with `parecord` (`pulseaudio-utils`, also for PipeWire) or `arecord` (`alsa-utils`).

### System dictation on macOS

macOS dictation (`Fn` `Fn`, or the microphone key) is a separate feature that needs no setup in Shale. It types through the standard macOS text-input protocol, which the composer implements, including provisional text that is revised while you speak. Where the audio is processed depends on your macOS settings.

---

## Read aloud

Choose **Read aloud** under a response, or **Read Last Response Aloud or Stop** in the Command Palette (`⌘K` / `Ctrl+K`). Code blocks are announced instead of read, and links are reduced to their label. Starting a dictation stops playback, and nothing is read aloud while the microphone is on.

System voices are the default and work offline:

| Platform | Engine |
| --- | --- |
| macOS | `AVSpeechSynthesizer` with the system voice |
| Windows | SAPI with the default voice |
| Linux | speech-dispatcher through `spd-say` |

Turn on **Use speech endpoint** to send the text to an OpenAI-compatible `{base}/audio/speech` endpoint instead. The server must support `response_format: "wav"`. Hosted endpoints bill for this, and the cost is not part of Shale's usage totals. Linux plays the result with `paplay` or `aplay`.

---

## Building without audio

Audio support is the default `native-audio` feature of `shale-app`:

```bash
cargo build --release -p shale-app --locked --no-default-features
```

In such a build the voice controls report that audio is not supported.
