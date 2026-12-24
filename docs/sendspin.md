# Music Assistant

The Invoke shows up in [Music Assistant](https://www.music-assistant.io/) by itself and plays in
time with your other speakers there. It speaks [Sendspin](https://www.sendspin-audio.com/), the
protocol that Music Assistant uses for its own speakers.

## Setting it up

You need Music Assistant 2.10 or newer, on the same network as the speaker.

1. Open the dashboard, go to **Settings**, **Services**, and switch on **Music Assistant**.
2. Switch on **Allow it without pairing**. The next section says why.
3. Open Music Assistant. The speaker is there under its name. Choose it and play something.

## Pairing isn't there yet

Everything between Music Assistant and the speaker is encrypted, so nobody can simply listen in. But
the speaker can't be paired yet, and without that neither side can be sure who the other one is. A
device on your network could put itself in between, and then it would hear what you play. That is
why it plays for nobody unless you allow it. While you do, any device on your home network can play
on this speaker, much like anyone there can already open its dashboard.

Music Assistant may offer to pair the speaker. Choose to connect it unpaired instead.

## Good to know

- **It gives way.** When something else starts to play on this speaker, it leaves its group in Music
  Assistant, and the other speakers there play on. The other way around, music from Music Assistant
  stops whatever plays here.
- **The volume is shared.** The ring, the dashboard and Music Assistant all move the same one. If
  the speaker is muted in Music Assistant, turning the ring ends that.
- **Groups are up to Music Assistant.** It keeps speakers together itself, so what it plays isn't
  passed on to an [Encore group](groups.md). While this speaker follows another one in such a group,
  Music Assistant shows it as not available.
- **One server at a time.** If you have two, the one that plays last gets the speaker.
- **The assistant can be heard.** The music gets quieter while it speaks.
- **Sync delay** is for a speaker that is behind the others, for example because of an amplifier. It
  makes this one play earlier. You can also set it in Music Assistant.
- **The sound isn't compressed**, which takes 2.3 Mbit/s: 48 kHz with 24 bit if there is a choice.

## When it doesn't work

| The Stage says | What it means |
|----------------|---------------|
| One more step | **Allow it without pairing** is off. |
| Waiting for Music Assistant | The speaker is there for everyone to see, but no server has come. |
| Connected to ... | Everything is ready. Choose the speaker there and play something. |
| Music Assistant has stopped | Maybe something else uses its port. The log says what is wrong. |

If Music Assistant doesn't find the speaker, check that both are on the same network, and that the
router passes on what devices announce there (*multicast* or *mDNS*). If Music Assistant runs in a
container, it needs the network of its host.

If the speaker is out of step with others, change **Sync delay** until the echo is gone. Speakers
that Music Assistant reaches in another way than Sendspin can't be in time with this one.

The log is on the Logs page, or in `/lsync/encore/encore.log`. Everything about this begins with
`Sendspin:`. It never contains what you play.

## How it works

```
Music Assistant ──► WebSocket ──► encrypted messages ──► session ──► player ──► mixer
      ▲             port 8928     (link.rs, noise.rs)       │        (in time)
      │ finds the speaker                                   └──► dashboard, ring, Home Assistant
      └── mDNS, by Encore
```

To the rest of Encore, this is a [plugin](plugins.md) like any other service. The code is in
`encore-firmware/src/sendspin/`, and the messages are those of the
[Sendspin specification](https://github.com/Sendspin/spec), as of its first release candidate.

### Who gets in

The speaker announces `_sendspin._tcp` on the network, and servers connect to it at
`ws://<speaker>:8928/sendspin`. Anyone can do that, so a stranger gets very little:

- Eight at a time may be on their way in or out, and no address gets more than three connections.
  They have 10 seconds to introduce themselves, and messages of no more than 64 KiB.
- Whoever sends too much has to wait, and whoever stops reading or answering is dropped.
- A page in a browser is turned away, because browsers say which page a connection comes from.
- Both sides agree on keys with Noise (`KKpsk2`, Curve25519, ChaCha20-Poly1305, SHA-256). The
  speaker's own key is in `/lsync/encore/sendspin_key`. Servers know the speaker by it, and a
  factory reset removes it.
- After that, the server says what it wants, and gets in or hears why not. Among several, the one
  that wants to play goes first.

A server that is in can play sound, set the volume, the mute and the delay, and show a title and a
cover. It can't do anything else, and none of it is trusted: every number has limits, only JPEG and
PNG are accepted as covers, and titles are only ever shown as text. If someone presses pause here and
the server plays on, the speaker is silent all the same, and leaves its group. A server can still start
something new later, because that looks the same as somebody pressing play there. To stop one that
means no good, switch Music Assistant off here.

Switching it off ends everything at once: the connections, the open port and the announcement. Others
may still list the speaker for up to two minutes, but they can't reach it any more.

### In time

Every piece of sound says when it is to be heard, by the clock of the server. So the speaker keeps
asking for the time, eight times in a row every few seconds, and works out how far the clocks are
apart and how they drift. The mixer notes when it comes for sound, so the player knows exactly when
the next sample will leave the sound card, and puts each beginning in its place.

After that, sound with 48 kHz is passed on as it is. But no two clocks run equally fast, so every now
and then the speaker is off by half a millisecond. Then it plays up to 0.4 percent slower or faster
for a moment, which nobody can hear. It only skips or waits where the server has left a gap, when
nothing came for a while, or if it is off by more than 25 milliseconds.

What can't be known here is how long an amplifier or the loudspeaker's own electronics take. That is
what **Sync delay** is for.

## Settings

They are on the Services page, and in the section [`[sendspin]`](config-reference.md#sendspin) of
the settings file, where you can also change the port.
