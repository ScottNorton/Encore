# Voice Assistant

Talk to [Home Assistant](https://www.home-assistant.io/voice_control/) with this speaker: ask
something, switch the lights, set a timer, or have announcements read out. The speaker is only the ear
and the mouth. Home Assistant finds the wake word, understands what you say, and answers.

> The first version of this, by [Coasterfreak212](https://github.com/Coasterfreak212), was used with a
> real Home Assistant. It has been rebuilt since then. That is tested with the library Home Assistant
> uses itself, but not yet with a real Home Assistant.

## What It Hears, and Who Gets It

**While Home Assistant waits for its wake word, it hears what is said near the speaker, all the time.**
The speaker can't find the wake word itself, so the sound has to go to your Home Assistant for that.

- **It is off** until you switch it on and enter the address of your Home Assistant. Without a valid
  address, nothing can connect.
- **You can see it.** One dim blue light stays on for as long as Home Assistant waits for the wake
  word. While you talk to it, the whole ring moves. The speaker checks what the ring really shows: if
  that light isn't on, no sound leaves the speaker.
- **The mute button on the back** switches the microphones off, whatever Home Assistant wants. The
  ring is red then.
- **Only speech is sent**, by default. While the room is quiet, nothing goes out. That saves network
  traffic, but it isn't a filter: whatever anybody says is sent, and so is a television.
- **Nobody can start it from afar.** The dashboard has no button to talk, because it has no login:
  everyone in your network could listen in. Home Assistant can only open the microphones after its
  wake word, or after a question of its own.
- **What you say isn't written down here.** The log and the dashboards don't show it. What Home
  Assistant does with it is up to its settings.

The address is not a password. Everyone who can open the dashboard can change it, and the connection
isn't encrypted. So only use this in a network that you trust.

## Setting It Up

**1. In Home Assistant,** under **Settings > Voice assistants**, open your assistant and choose what
turns speech into text and text into speech. For the wake word, install the **openWakeWord** add-on and
choose a word there. Without one, you can still hold the button to talk.

**2. On the speaker,** open **Settings > Services**, switch on **Voice assistant**, and enter the IP
address of your Home Assistant. Give Home Assistant a fixed address in your router, because this stops
working if it changes.

**3. Back in Home Assistant,** under **Settings > Devices & services**, the speaker shows up as
**Wyoming Protocol**. If it doesn't, add that integration by hand, with the speaker's IP address and
port 10700.

The card on the speaker's Services page then says **Ready for the wake word**.

## Using It

| | |
|---|---|
| **Say the wake word** | The music gets quieter, and it listens. |
| **Hold the button on top** | The same without the wake word. |
| **Touch the top while it listens or thinks** | It forgets about it. Home Assistant is gone for a few seconds then, because it can't be stopped in any other way. |
| **Touch the top while it speaks** | It stops. |
| **Hold the button while it speaks** | It stops, and listens to you. |
| **Touch the top while a timer rings** | The timer stops. It does so by itself after a minute. |

Spotify's music pauses while you talk, because it may not be mixed with other sound. Spotify also can't
be [controlled by voice](spotify.md#good-to-know).

## The Ring

You can choose between two looks:

- **Harman's lights.** Harman's last firmware no longer has the files for listening, thinking,
  speaking and the timer. If yours doesn't, you see the classic ring instead.
- **Classic ring.** Blue lights that breathe while it listens, circle while it thinks, and follow the
  voice while it speaks. The Lights page shows them.

However dark you have set the ring, this never gets completely dark.

## If Something Doesn't Work

| What you see | What to do |
|---|---|
| **One more step** | The address of your Home Assistant is missing, or it isn't one. |
| **Waiting for Home Assistant** | Look in the [log](troubleshooting.md). If it says that only another address may connect, that is the one Home Assistant really has. |
| **Ready**, but no wake word | Home Assistant has none set up for this assistant. |
| **The ring flashes for a moment** | Something went wrong, or the microphones are off. The log has Home Assistant's code for it, such as `stt-no-text-recognized`: it didn't understand anything. |
| **It keeps thinking for a minute** | Home Assistant had nothing to say, and doesn't tell the speaker. Touch the top to go on at once. |

The settings are also in the [settings file](config-reference.md#voice).

## For Developers

`voice/` has everything that exists only once: the microphones, the ring, the button, the voice in the
mixer, and all limits. `voice/talk.rs` has the rules of a conversation, which know neither time nor
network, so all of them are tested. A protocol only translates. `wyoming/` is the first one, and
implements `voice::Assistant`.

`make test-voice` talks to a pretend speaker with the library that Home Assistant uses itself.
