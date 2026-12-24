# Adding a service

Everything that plays music on the speaker (Spotify, a phone over Bluetooth, and whatever comes next)
plugs into the same socket. Encore does the rest once for all of them: the player on the Stage, the
button on top, the volume, who may play, groups, Home Assistant, and switching it on and off.

```
                 ┌───────────── card: who it is, its switch, its settings
                 │
 service ──► plugin ──► sound ────────► mixer
 (Spotify,      │  ◄─── orders ◄──┐
  a phone,      │  ───► playing ──┴── desk ◄──► dashboards, button, Home Assistant, group
  ...)          │  ◄──► volume         │
                │                      └── turns: who may play
                └── anything else is its own business
```

The code is in `encore/crates/encore-firmware/src/plugin/`. What the dashboard gets to see is in
`encore/crates/encore-common/src/service.rs`.

## Built in, not installed

A plugin is part of Encore. There is no way to add one to a running speaker, and that is on purpose:
Encore runs as root on a device with microphones, and code from anywhere else would have both. A
program that isn't ours, such as Spotify's Soloist, runs in a locked folder of its own
(`spotify/room.rs`), and only the part that looks after it is a plugin.

## Five steps

Say you want to add a radio.

**1. Settings.** Add a section to `EncoreConfigFile` in `encore-common/src/config.rs`. Something new
starts switched off.

**2. A card.** It says who the service is. The dashboard draws its row on the Services page and its
station on the tuner from it, so there is nothing to add there.

```rust
pub static CARD: Card = Card {
    id: "radio",
    name: "Radio",
    about: "Plays stations from the internet.",
    has_logo: false,
    has_page: false,
    manners: Manners::Player,
    never_spoken: false,
    shared_in_group: true,
    power: Power {
        get: |c| c.radio.enabled,
        set: |c, on| c.radio.enabled = on,
        at_once: true,
    },
    fields: &[/* its settings */],
};
```

| On the card | Means |
|---|---|
| `manners` | How it shares the speaker. A `Player` pauses when it loses its turn, and only gets quieter while the assistant speaks. `NeverMixed` is a player whose music is never heard together with anything else, so it pauses for the assistant, too. A `Phone` also brings short sounds, such as notifications, and only longer ones take the turn. |
| `never_spoken` | What someone says to the assistant doesn't reach it. |
| `shared_in_group` | The other speakers of a [group](groups.md) play the same. `false` is for a service that brings speakers together itself. |
| `fields` | Its settings: a switch, a choice from a list, a number, or the address of a device. There are also a key, and an address that somebody has to confirm at the speaker, but only the voice assistant has those so far. |
| `has_logo` | Its logo goes with everything it plays. The files are `branding/<id>-logo-white.svg`, `-logo-black`, `-icon-white` and `-icon-black`. |
| `has_page` | A switch isn't enough, so the dashboard has a page for it. That is the only case in which you change the dashboard. |
| `power.at_once` | The switch works without restarting the speaker. |

**3. The plugin.** It implements `Plugin` and gets a `Plug`:

```rust
#[async_trait::async_trait]
impl Plugin for Radio {
    fn card(&self) -> &'static Card {
        &CARD
    }

    async fn run(&mut self, stop: &mut Stop) -> Result<()> {
        loop {
            tokio::select! {
                _ = stop.wait() => return Ok(()),
                Some(order) = self.plug.orders.recv() => self.obey(order),
                // ...the work, with sound going to self.plug.sound
            }
            self.plug.show.playing(self.playing());
        }
    }
}
```

`Playing` says what plays and which orders work right now. While nothing plays, its `prompt` says what
to do next, for example "Choose a station". Call `show.playing` as often as you like: only news is
sent on. A cover is usually an address on the web. If the service gets the picture itself, `show.cover`
keeps it and returns an address for it.

**4. One line in `main.rs`**, next to the others:

```rust
let plug = desk.join(&radio::CARD, audio.add_source().slot);
mgr.start(Box::new(plug.runner(|plug| radio::Radio::new(plug))));
```

**5. Tests.** `plugin::card::check(&CARD)` goes through the card and every setting on it. The rest is
listed below.

## What every plugin promises

- **Off means off.** Switched off, it runs nothing, opens no port, and doesn't show up on the network.
  `run` is only called while the switch is on.
- **It stops when it is told to**, within five seconds, also in the middle of a download or while it
  connects, and leaves nothing behind: no process, no open port, no name on the network. The name
  goes by itself if you put it up with `plugin::sign::Sign`.
- **"Pause" makes it silent**, and `is_playing` says so soon after.
- **It gives way.** When another service plays, it gets `GiveWay`. That is the same as "pause", except
  for a service that plays on several speakers: there, the others go on.
- **It never starts by itself.** Only because someone wants it, here or in its own app.
- **It offers no button that doesn't work** (`Can`).
- **It checks everything that comes over the network**, and refuses what it doesn't understand. There
  is no login on the home network, so assume that anyone can send anything.
- **It doesn't log what people listen to**, and what others can write to the log has a limit
  (`plugin/quota.rs`), because the log is on flash.
- **It limits its memory.** The speaker has 512 MB for everything. Limit every buffer that someone
  else fills.
- **It is silent while another speaker of the group leads** (`plug.following`).
- **It can fail.** After an error or a panic it goes silent and is started again. If that happens three
  times, it waits until someone uses its switch or presses **Restart** on the Health page. The other
  services don't notice.

## What is there already

Please use these instead of writing your own. They have the limits and the tests that this takes.

| | |
|---|---|
| `entrance.rs`, `tickets.rs` | A port that others connect to: who may come in, how many, how long they may take to say who they are, and one line in the log for each of them. |
| `plugin/sign.rs` | The name on the network, for as long as the port is open. |
| `noise.rs` | What encrypted connections with a Noise handshake have in common. |
| `http.rs` | A single request, also encrypted, to a place that you have already checked. |
| `press.rs` | Waiting until somebody presses the button on the speaker, for what nobody may do from afar. |
| `audio/resample.rs` | From another sample rate to 48 kHz. |

## Examples

Spotify (`spotify/life.rs`) is the example to follow for a service that has a program of its own, and
Music Assistant (`sendspin/mod.rs`) for one that others connect to. Bluetooth is older than the
socket: it has a card and a `Plug`, but runs by itself, so its switch only takes effect after a
restart.

Music services get no access to the microphones. A `Plug` has none, and a pull request that adds one
to a music service won't be merged. Only the [voice assistant](voice-assistant.md) has them. It uses the
same socket, but it isn't music: it has no place on the Stage, no turn, and gets no orders
(`Manners::Voice`).

Another way to talk to an assistant isn't a new plugin. It is a translator for the one that is there:
implement `voice::Assistant`, as `esphome/` and `wyoming/` do. It never sees the microphones either,
only the sound that the core lets out while the ring shows it.

## The sound

`plug.sound` takes 48 kHz stereo, and the mixer comes for 256 frames every 5.3 ms. Keep a little more
than that in it, call `set_active` for as long as you play, and `clear` it to be silent at once. If
something has to be heard at a certain moment, `latency` says how long the next sample will take, to
a fraction of a millisecond.

## Who may play

Whoever started last. The others are silenced and asked to pause. The details, such as what happens
when a phone moves its own music from Bluetooth to Spotify, are in `plugin/turns.rs` with a test for
each.

The button on top belongs to whoever plays, or else to whoever played last. In a
[group](groups.md), it belongs to the speaker that leads.

## The volume

There is one for the whole speaker. A service whose app has a volume slider follows
`plug.volume.level`, and passes on what someone does there:

- `volume.set` also changes the other speakers of the group. That is right for a slider that someone
  moves for the music.
- `volume.set_here` only changes this speaker. That is right for something that also sends its volume
  by itself, like a phone when it connects.

## What the dashboard and others send

| | |
|---|---|
| `POST /api/services/<id>` with `{"key": "enabled", "value": true}` | Switches a service on or off. Any setting on its card works the same way. Whatever isn't on the card is refused. |
| WebSocket: `Order` with a `service` and an `order` | Play, pause and so on, for one service or, without a `service`, for the one in front. |
| WebSocket: `Services`, `Playing`, `InFront` | What the speaker tells the dashboards: which services there are, what each one is doing, and which one the button belongs to. |
