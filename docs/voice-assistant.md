# Wyoming Voice Assistant & Cortana LED Ring

Encore turns the Harman Kardon Invoke into a hands-free **Wyoming Protocol** voice satellite for Home Assistant Assist, complete with Cortana-inspired voice-reactive LED ring animations, automatic music ducking, and mDNS auto-discovery.

---

## How It Works

Encore runs a Wyoming TCP server (default port `10700`) and advertises `_wyoming._tcp` over mDNS so Home Assistant discovers the speaker automatically.

When Home Assistant connects and sends `run-satellite`, Encore immediately arms a hands-free pipeline (`run-pipeline` with `start_stage: "wake"`, `end_stage: "tts"`, `restart_on_end: true`) and streams 16 kHz / 16-bit mono microphone audio from the Invoke's capture pipeline to Home Assistant:

1. **Idle / Armed** — Microphone audio streams to Home Assistant's wake word engine (e.g., `openWakeWord`). Optionally gated by Encore's pure-Rust **Local VAD Gate** to reduce LAN traffic when the room is silent.
2. **Wake Word Detected (`Listening`)** — Music ducks automatically and the 13-LED ring plays **Cortana Listening** (a cyan/sky-blue breathing halo with a rotating highlight).
3. **Speech-to-Text & Intent (`Thinking`)** — Once you finish speaking, the ring transitions to **Cortana Thinking** (dual opposing cyan/cobalt orbital arcs).
4. **TTS / Announcement (`Speaking`)** — Outgoing audio is decoded (mono or stereo), resampled to 48 kHz, and paced through an unbounded queue into the mixer. The ring plays **Cortana Speaking** (a voice-reactive cyan-to-white bloom driven live by the TTS audio envelope).
5. **Complete (`Idle`)** — Once the final 512-sample mixer period drains, Encore sends `played` to Home Assistant, restores ducked music, unmutes the mic, and clears the ring (or restores the red mic-mute indicator if muted).

---

## Setup Guide (Home Assistant + openWakeWord)

### 1. Install openWakeWord
- **Home Assistant OS / Supervised:**
  1. Go to **Settings → Add-ons → Add-on Store**, install **openWakeWord**, enable **Start on boot**, and start it.
  2. Home Assistant will auto-discover **openWakeWord** under **Settings → Devices & Services** — click **Configure → Submit**.
- **Home Assistant Container (Docker):**
  Run `rhasspy/wyoming-openwakeword` on port `10400`, then add it via **Settings → Devices & Services → + Add Integration → Wyoming Protocol**.

### 2. Configure Your Assist Pipeline
1. Go to **Settings → Voice Assistants** and open your **Default** pipeline.
2. Ensure **Speech-to-text** (e.g., Whisper or Home Assistant Cloud) and **Text-to-speech** (e.g., Piper or Home Assistant Cloud) are selected.
3. Under **Wake word**, select **openWakeWord** and pick a wake word model (e.g., `ok nabu`, `hey jarvis`, `alexa`, or a custom `.tflite` model).

### 3. Connect Your Invoke
1. Go to **Settings → Devices & Services**.
2. Your Invoke should appear automatically under **Wyoming Protocol** (via `_wyoming._tcp`). Click **Configure → Submit**.
   - To add manually: click **+ Add Integration → Wyoming Protocol** and enter your speaker's IP address and port `10700` (or your configured listen port).
3. Open the Invoke device in Home Assistant and verify its **Assistant** entity is set to your configured pipeline.
4. In the Encore WebUI (**Settings → Integrations**), the Wyoming status bar should read:
   `Connected (Ready for wake word) · Port 10700`.

---

## Controls & Interactions

| Action | Behavior |
|---|---|
| **Say your wake word** | Ducks music, starts listening, processes intent, and speaks the response. |
| **Push to Talk** (Invoke top button or WebUI **Settings → Integrations → Push to Talk**) | Immediately starts an ASR-only listening session (`start_stage: "asr"`) without needing the wake word, then automatically re-arms hands-free wake-word detection afterward. |
| **Tap any button while speaking** | Immediately cuts off a long TTS response, sends `played` to Home Assistant, restores music, clears the ring, and re-arms the wake word. |
| **Push to Talk while speaking** | Cuts off the current TTS response and immediately starts listening for a new command. |
| **Tap any button during a timer alert** | Dismisses the timer alert animation and returns to idle. |
| **`assist_satellite.announce`** | Plays Home Assistant announcements in full (using the unbounded TTS queue so long announcements are never truncated) with music ducking and the speaking ring. |

---

## Cortana LED Animations

Encore includes four built-in 13-LED procedural animations modeled after the Invoke's original Cortana ring, with matching live canvas previews in the WebUI (**Lights** page):

- **`CortanaListening`** — Soft cyan/sky-blue breathing halo with a smooth rotating highlight.
- **`CortanaThinking`** — Dual opposing cyan and cobalt arcs orbiting smoothly at 30 fps.
- **`CortanaSpeaking { level }`** — Voice-reactive cyan-to-white bloom scaled in real time by the RMS amplitude of the outgoing TTS audio.
- **`CortanaError`** — Amber-red double pulse that auto-clears back to idle after ~1.8 s.

You can switch between **Cortana LED Animations** and **Stock `.bin` animations** (with automatic fallback to Cortana if a `.bin` file is missing) in **Settings → Integrations**.

---

## Configuration

All Wyoming settings can be changed live in the WebUI under **Settings → Integrations** (no reboot required) or edited in `/lsync/encore/config.toml`:

```toml
[wyoming]
enabled = true          # Enables Wyoming TCP server and _wyoming._tcp mDNS advertisement
server_port = 10700     # TCP listen port (default: 10700)
led_style = "cortana"   # "cortana" (voice-reactive ring) or "stock" (.bin with fallback)
local_vad = false       # Pure-Rust RMS energy VAD gate with 500 ms pre-roll & 1.5 s hangover
```

---

## Nuances & Known Limitations

- **No voice barge-in during TTS:** Home Assistant's Wyoming satellite integration pauses wake-word detection while TTS is playing and waits for `played` before restarting the `wake` stage. To interrupt a long response immediately, tap any button on the Invoke (or click **Push to Talk** in the WebUI). True voice barge-in would require an on-device wake-word engine plus acoustic echo cancellation.
- **Local VAD Gate (`local_vad = true`):** Reduces continuous LAN audio traffic when the room is quiet by only streaming audio when RMS speech energy exceeds the threshold (including a 500 ms pre-roll ring buffer so the start of the wake word isn't clipped, and a 1.5 s hangover). Leave it `false` (default) for maximum wake-word sensitivity in noisy rooms.
- **Stock SHARC DSP wake word:** The Invoke's stock DSP wake-word trigger is locked to `"Hey Cortana"` and is intentionally not used so you can choose any wake word in Home Assistant.
- **Audio mixer drain:** Encore's mixer consumes audio in 512-sample periods (256 stereo frames). On `audio-stop`, Encore pads the final tail to a 512-sample boundary so the last milliseconds of speech play cleanly before sending `played`.
