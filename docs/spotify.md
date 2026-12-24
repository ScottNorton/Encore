# Spotify

The Invoke shows up in the Spotify app like any other speaker. It plays through
[Soloist](https://developer.spotify.com/personal/documentation/soloist), a player that Spotify
makes for devices like this one, in up to lossless quality.

Encore isn't made, checked or supported by Spotify.

## Setting it up

You need Spotify Premium and about two minutes, once per speaker.

1. Open the dashboard and press **Set up Spotify** on the Stage.
2. Press **Open Spotify's key page**, sign in, and generate a key. If Spotify asks you to accept
   its terms or to create an app first, do that and come back to the page.
3. Paste the key into the dashboard, read and accept the terms, and press **Set up Spotify**.
4. The ring fills up while the speaker loads the player. When it asks you to, open the Spotify app
   on the same Wi-Fi, play something, tap the devices symbol, and choose the speaker.

The key is only for you. Everyone else who sets up a speaker needs a key of their own.

To stop using it, open **Settings**, **Services**, and either switch Spotify off or open its page
and press **Remove Spotify from this speaker**. That deletes the key and the login from the speaker.

## Good to know

- **It is loaded again after every start.** Spotify doesn't allow passing Soloist on, so each
  speaker gets it straight from Spotify, about 13 MB. It is unpacked and run in memory. Nothing
  but your key and login is ever written to the flash storage, which only survives a limited
  number of writes. After switching the speaker on, Spotify is ready as soon as that is done.
- **It keeps itself up to date.** Each version of Soloist only works for 90 days. Once a week, when
  the speaker has been quiet for a while, Encore looks for a new one.
- **The volume is shared.** The ring, the dashboard and the volume in the Spotify app are one and
  the same.
- **Spotify isn't mixed with anything.** That is one of Spotify's rules. When the voice assistant
  answers, the music pauses and goes on afterwards. When a phone starts to play over Bluetooth,
  Spotify stops, and the other way around.
- **No voice control.** Also one of Spotify's rules. Buttons and automations in Home Assistant work,
  but commands that come from the assistant within ten seconds after you spoke are ignored.
- **Some controls may be missing.** Spotify decides what is possible, depending on the
  subscription and on what is playing.
- **Update the apps too.** The desktop and mobile apps only show the setup if they are as new as the
  speaker's software. The dashboard in the browser always is.
- **Sound quality** is a setting of the Spotify app, under *Media quality*. **Even out loudness** is
  on the Services page.

## When it doesn't work

The Stage says what is wrong and has a button for what you can do about it.

| It says | What it means |
|---------|---------------|
| Waiting for the internet | The speaker isn't on your Wi-Fi, has no internet, or couldn't set its clock yet. |
| Can't reach Spotify | The download failed. The speaker tries again by itself. |
| Spotify didn't accept the key | Generate a new key and enter it. An old key stops working when you replace it. |
| Not enough memory | Something else needs the memory. Restart the speaker. |
| Encore needs an update | Spotify's new player needs something this version of Encore doesn't have. The log says what. |
| Spotify's player keeps stopping | It has stopped six times in a row. The log has its last words. |
| Not part of this build | Encore was built with `SKIP_SPOTIFY=1`. |

If the speaker doesn't show up in the Spotify app, check that the phone is on the same network, and
that the router doesn't keep devices apart (often called *client isolation* or *guest network*).
In a [group](groups.md#spotify-and-bluetooth-in-a-group), only one speaker shows up, under the group's name.

The log is on the Logs page, or in `/lsync/encore/encore.log`. It never contains your key or what
you play.

## How it works

```
Spotify app ──Wi-Fi──► Soloist, locked into a folder in RAM
     ▲                    │ sound              ▲ commands, events
     │ finds the          ▼                    │ (WebSocket)
     │ speaker      libpulse stand-in ──► Encore ──► mixer ──► speaker
     └── mDNS, by Encore                       └──► dashboard, ring, Home Assistant
```

### Starting

To the rest of Encore, Spotify is a [plugin](plugins.md) like any other service. `spotify/life.rs`
goes through these steps, and starts over when something goes wrong:

1. Wait for the network and the clock, without which no encrypted connection works.
2. Make a RAM disk and put in the libraries from the Encore binary.
3. Fetch Soloist from `soloist-builds.spotifycdn.com` over HTTPS and unpack it while it arrives.
4. Make the program and its libraries read-only.
5. Give Soloist the saved login, or a new key on its standard input.
6. Start it, connect to its WebSocket, find the port where it waits for Spotify apps, and announce
   that over mDNS.

### Locked in

Soloist is closed source, replaces itself every few weeks and listens on the network, while
everything else on the speaker runs as root. So Encore trusts it with as little as possible
(`spotify/room.rs`):

- It has a user of its own (5317) without any rights, and can't get any (`no_new_privs`).
- It sees a root folder with nothing in it but itself, its libraries, and a few harmless devices.
  It can't change any of that, and nothing can be started from where it can write.
- It can't see or touch other processes, and gets no open files from Encore.
- Its processes, open files and folders have limits. Encore ends it when the speaker gets short of
  memory, and if the memory runs out all at once, it is the first to go.
- It can't use the dashboard's API, which trusts everyone on the home network.
- It can't get to what other devices at home are managed through: SSH (port 22), web pages (80 and
  443), and the ports of other speakers for SSH over the cable (2222), Music Assistant (8928), the
  voice assistant (10700) and groups (48200 and 48201). The firewall blocks these for every program
  on the speaker, because the speaker's kernel can't tell programs apart. Encore itself only needs
  the group ports, and gets through because it uses ports of its own that only root can.
- Nothing can keep it from connecting to other services on the same speaker, such as SSH, and a speaker
  without a password of its own may still accept the old one, which is public. But a guard looks for
  such connections ten times a second for as long as the player's folder exists, and ends the player
  at once. It does the same if the player is connected to one of the TCP ports above on another
  device, or uses a port that belongs to Encore. The dashboard is left out, because it turns the
  player away itself, and ad blockers for the whole home can lead the player there by mistake.
- Ending it ends every process of its user at the same moment, whatever they do to hide.
- Its own messages only reach the log when they are about a problem, without anything in quotes,
  and not more than a dozen in five minutes. Once someone has signed in, only known technical words
  are taken from them, because any other could be the name of a song.

What this doesn't cover:

- **Public or shared addresses at home.** The firewall only knows the usual private ones, such as
  `192.168.x.x`.
- **Other ports at home,** for example of a printer, a media server or an MQTT broker. The player can
  connect to those like any other device in the network.
- **A speaker whose voice assistant or dashboard uses another port** than usual.

If your router sends all web traffic through a proxy at home, or your DNS server says that Spotify is
at a private address, the player can't get there.

An MQTT broker for Home Assistant can't be on one of these ports, because Encore couldn't reach it
either. Its usual port, 1883, is fine.

At its start, the log says whether the firewall blocks these ports, and when Spotify starts, whether
that has been tried and works. If the firewall doesn't work, only the guard is left. Then it also
ends an honest player that is connected to a web page at home, which an ad blocker could cause.

IPv6 is switched off on the speaker. Its kernel can't filter that, and nothing here needs it.

These walls have a weak spot: the speaker's kernel is from 2013, and nobody fixes its holes any
more. They make it much harder to get from Spotify's player to the rest of the speaker, but not
impossible.

### Sound

Soloist plays through PulseAudio. The speaker doesn't have that, so Encore brings a small library
with the same functions (`encore/crates/encore-pulse`), which passes the sound on through a local
socket (`encore/crates/encore-audio-link`). On the other side, `spotify/audio.rs` and
`spotify/deck.rs` bring it to the speaker's 48 kHz and into the mixer, and report back what has
been heard, so that the position in the app is right.

### The libraries

Soloist needs glibc and the C++ library. `scripts/build/build_spotify_runtime.py` takes them,
unmodified, from Debian packages with fixed checksums, adds the PulseAudio stand-in, checks that
everything fits together, and packs it. `make encore` runs it and makes the result part of the
binary. That adds 2 MB. `SKIP_SPOTIFY=1 make encore` builds without it.

### The logo

Spotify wants its logo next to everything that comes from it. But its permission can't be passed
on, so the files can't be in a repository that lets everyone copy and change what is in it.
`scripts/build/fetch_spotify_logos.py` gets them from Spotify instead, and Git ignores them. If that
fails, the build goes on, and the dashboard shows the word "Spotify". A build that others get needs
the logo: `RELEASE=1 make encore` insists on it.

If you change the dashboard, keep to Spotify's
[guidelines](https://developer.spotify.com/documentation/design): the logo at least 70 pixels wide
or the icon at least 21, half the icon's height free on every side, white on dark and black on
light, and never changed, animated, covered or next to another brand's logo.

### The API

| Request | Does |
|---------|------|
| `POST /api/spotify` with `{"key": "...", "agreed": true}` | Sets Spotify up, or replaces the key |
| `DELETE /api/spotify` | Removes the key and the login |

`agreed` means that the owner has accepted the terms the dashboard shows. Nothing ever returns the
key. Everything else works as for [all services](plugins.md#what-the-dashboard-and-others-send).

### Testing

`make test` covers most of it. Two more need Linux:

- `make test-spotify` tries the firewall in a network of its own. It also locks a stand-in for
  Soloist in as root and takes it through a whole life:
  setup, music, calls in between, crashes, wrong keys, restarts.
- `make test-spotify-arm` does the same on emulated 32-bit ARM with the libraries from Debian.

To see the dashboard in every state without a speaker, serve `encore/web` and open it with
`?demo=` and the name of a scene, for example `?demo=needs_key`, `?demo=downloading` or
`?demo=problem`. They are listed in `encore-wasm/src/demo.rs`.
