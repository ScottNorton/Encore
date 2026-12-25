# Voice Assistant

Talk to [Home Assistant](https://www.home-assistant.io/voice_control/) with this speaker: ask
something, switch the lights, set a timer, or have announcements read out. The speaker is only the ear
and the mouth. Home Assistant finds the wake word, understands what you say, and answers.

> The first version of this is by [Coasterfreak212](https://github.com/Coasterfreak212). It has been
> rebuilt since then, and the new one [works with their real Home Assistant](https://github.com/ScottNorton/Encore/discussions/80), too. More reports are
> welcome.

## What It Hears, and Who Gets It

**While Home Assistant waits for its wake word, it hears what is said near the speaker, all the time.**
The speaker can't find the wake word itself, so the sound has to go to your Home Assistant for that.

- **It is off** until you switch it on and somebody presses the button on the speaker. The dashboard
  has no login, so the settings alone aren't enough: a long press of the Bluetooth button confirms who
  may listen.
- **You can see it.** One dim blue light in the middle stays on for as long as Home Assistant waits for the wake
  word, whatever else the ring shows. While you talk to it, the whole ring moves. The speaker checks what
  the ring really shows: if that light isn't on, no sound leaves the speaker.
- **The mute button on the back** switches the microphones off, whatever Home Assistant wants. The
  ring is red then, except while it shows something else for a moment, such as the volume. Only the same
  button switches them on again, or a factory reset, after which nobody may listen any more. A restart
  doesn't. If they were muted in the dashboard, they can also be switched on there.
- **Only speech is sent**, by default. While the room is quiet, nothing goes out. That saves network
  traffic, but it isn't a filter: whatever anybody says is sent, and so is a television.
- **Nobody can start it from afar.** The dashboard has no button to talk, because it has no login:
  everyone in your network could listen in. Home Assistant can only open the microphones after its
  wake word, or after a question of its own.
- **What you say isn't written down here.** The log and the dashboards don't show it. What Home
  Assistant does with it is up to its settings.

**The key** protects the connection, which is encrypted. The speaker only makes one, or a new one, after
a long press of its Bluetooth button. The page that asked for it
shows it once. After that, nobody can look it up, and it is neither in the settings file nor in the log.
A factory reset deletes it.

**With Wyoming,** the other kind of connection, there is no key. Instead, you confirm the address of your
Home Assistant with a long press of the same button. Any other address needs a press of its own, and so
does the same one after you have made a key or reset the speaker. But an address isn't a password:
another device in your network can pretend to have it. And nothing is encrypted. So only use that in a
network that you trust.

If you go back to ESPHome, make a new key. Otherwise the address stays confirmed, and everyone who can open
the dashboard can switch back to Wyoming with it.

**What this can't stop,** because the dashboard has no login:

- Somebody in your network can install a program of their own on the speaker as an update. It could do
  anything, also without a light on the ring.
- They can also move the speaker to a Wi-Fi network of their own, where any device can have the address
  that you have confirmed. The key of ESPHome protects you from that.
- Until you [set a password for SSH](troubleshooting.md#ssh-access), the old one that every speaker had
  still works, and whoever has it can change everything.

So only let people into your network whom you trust. If you want to be sure that nobody listens, unplug the
speaker.

## Setting It Up

**1. In Home Assistant,** under **Settings > Voice assistants**, open your assistant and choose what
turns speech into text and text into speech. For the wake word, install the **openWakeWord** add-on and
choose a word there. Without one, you can still hold the button to talk.

**2. On the speaker,** open **Settings > Services** and switch on **Voice assistant**. Press **Make a new
key**, and then hold the Bluetooth button on the speaker until the page shows the key. Leave the page
open: it shows the key only this once.

**3. Back in Home Assistant,** under **Settings > Devices & services**, the speaker shows up as
**ESPHome**. If it doesn't, add that integration by hand, with the speaker's IP address and port 6053.
Home Assistant then asks for the key.

Better still, also enter the IP address of your Home Assistant on the speaker. Then nothing else can
connect, even with the key, and no other device can get in the way by trying. The speaker talks to one
Home Assistant at a time, so don't give the key to two of them: they would keep throwing each other out. Give Home Assistant a fixed address in your router in that case, because
this stops working if it changes.

The card on the speaker's Services page then says **Ready for the wake word**.

### ESPHome or Wyoming

Both do the same for you, but ESPHome does more, so it is what you get if you don't choose.

| | ESPHome | Wyoming |
|---|---|---|
| Encrypted | Yes, with a key | No |
| Can ask you something back, and hears the answer | Yes | No |
| Home Assistant sets the volume | Yes | No |
| Answers begin while a language model is still thinking | Yes | It depends on the voice |
| Shows up in Home Assistant as | ESPHome, port 6053 | Wyoming Protocol, port 10700 |

For Wyoming, choose it as the **Connection** and enter the address of your Home Assistant. Then press
**Let ... listen** below it, and hold the Bluetooth button on the speaker until the page says that it is
confirmed. If you had voice switched on before there was a choice, it stays with Wyoming, and needs that
press once.

With ESPHome, Home Assistant also gets a player for this speaker. It sets the volume and plays
announcements, but no music: that is what Spotify, [Music Assistant](sendspin.md) and Bluetooth are for.

## Using It

| | |
|---|---|
| **Say the wake word** | The music gets quieter, and it listens. |
| **Hold the button on top** | The same without the wake word. |
| **Touch the top while it listens or thinks** | It forgets about it. With Wyoming, Home Assistant is gone for a few seconds then, because it can't be stopped in any other way. |
| **Touch the top while it speaks** | It stops. |
| **Hold the button while it speaks** | It stops, and listens to you. |
| **Touch the top while a timer rings** | The timer stops. It does so by itself after a minute. |

Spotify's music pauses while you talk, because it may not be mixed with other sound. Spotify also can't
be [controlled by voice](spotify.md#good-to-know).

## The Ring

You can choose between two looks:

- **Harman's.** Harman's last firmware no longer has the files for listening, thinking,
  speaking and the timer. If yours doesn't, you see the classic ring instead.
- **Classic.** Blue lights that breathe while it listens, circle while it thinks, and follow the
  voice while it speaks. The Lights page shows them.

## If Something Doesn't Work

| What you see | What to do |
|---|---|
| **One more step** | The key or the address of your Home Assistant is missing, or nobody has confirmed the address at the speaker. The text next to it says which. |
| **Home Assistant says that the key is wrong** | Make a new one, and enter it there. |
| **Waiting for Home Assistant** | Look in the [log](troubleshooting.md). If it says that only another address may connect, that is the one Home Assistant really has. With "a different key", Home Assistant still has an old one. |
| **It understands you, but says nothing** | The log says why. The speaker only fetches answers from Home Assistant itself, so its address under **Settings > System > Network** has to lead there, and not to a proxy on another device. If it starts with `https`, its certificate has to be one that browsers trust. The speaker also blocks ports 80 and 443 of other devices at home, which an address without a port leads to. Use Home Assistant's own port there, usually `:8123`. |
| **Ready**, but no wake word | Home Assistant has none set up for this assistant. Once it has one, it takes up to a minute. |
| **The ring flashes for a moment** | Something went wrong, or the microphones are off. The log has Home Assistant's code for it, such as `stt-no-text-recognized`: it didn't understand anything. |
| **It keeps thinking for a minute** | Only with Wyoming: Home Assistant had nothing to say, and doesn't tell the speaker. Touch the top to go on at once. |

The settings are also in the [settings file](config-reference.md#voice).

## For Developers

`voice/` has everything that exists only once: the microphones, the ring, the button, the voice in the
mixer, and all limits. `voice/talk.rs` has the rules of a conversation, which know neither time nor
network, so all of them are tested. A protocol only translates: `esphome/` and `wyoming/`
implement `voice::Assistant`. Only one of them is open at a time.

`voice/access.rs` keeps what somebody has confirmed at the speaker, and `Settings::door` in
`voice/mod.rs` is the only place that decides who may connect. `web/voice.rs` takes the requests. Both sides of the connection, and what Home
Assistant expects from it, are described at the top of `esphome/mod.rs`.

`make test-voice` talks to a pretend speaker with the libraries that Home Assistant uses itself.
