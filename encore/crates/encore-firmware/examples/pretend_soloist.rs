//! A stand-in for Spotify's Soloist, for the tests in `src/spotify/life.rs`.
//!
//! As far as Spotify documents it, it takes the same options, keeps the same files, says the same
//! things and plays through the same library. Some keys make it misbehave.

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod linux {
    use encore_pulse::{abi::*, context::*, mainloop::*, stream::*};
    use serde_json::{json, Value};
    use std::ffi::{c_void, CStr};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::exit;
    use std::ptr::{null, null_mut};
    use std::sync::mpsc::{channel, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio_tungstenite::tungstenite::{self, Message};

    struct Soloist {
        data: PathBuf,
        name: String,
        key: String,
        signed_in: bool,
        active: bool,
        playing: bool,
        volume: u64,
        track: u32,
        listeners: Vec<Sender<String>>,
    }

    type Shared = Arc<Mutex<Soloist>>;

    fn fail(why: &str) -> ! {
        eprintln!("E {why}");
        exit(1)
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match args[..] {
            ["--version"] => println!("soloist 2.1.0.999 build 1 (20261222) (linux/pretend)"),
            ["setup-api-key", "--data-dir", data] => {
                let mut key = String::new();
                std::io::stdin().read_line(&mut key).unwrap();
                fs::write(Path::new(data).join("api_key"), key.trim()).unwrap();
            }
            _ => run(&args),
        }
    }

    fn run(args: &[&str]) {
        let mut s = Soloist {
            data: PathBuf::new(),
            name: String::new(),
            key: String::new(),
            signed_in: false,
            active: false,
            playing: false,
            volume: 40,
            track: 1,
            listeners: Vec::new(),
        };
        let mut rest = args.iter();
        let mut passthrough = false;
        while let Some(option) = rest.next() {
            if *option == "--volume-passthrough" {
                passthrough = true;
                continue;
            }
            let value = rest.next().unwrap_or_else(|| fail("a value is missing"));
            match *option {
                "--device-name" => s.name = value.to_string(),
                "--data-dir" => s.data = value.into(),
                "--cache-dir" => fs::write(Path::new(value).join("song"), "x").unwrap(),
                "--cache-size" => assert!(matches!(value.parse::<u32>(), Ok(0 | 100..))),
                "--initial-volume" => s.volume = value.parse().unwrap(),
                "--volume-normalization" => {
                    assert!(["off", "quiet", "normal", "loud", "auto"].contains(value))
                }
                "--integrator-name" => assert_eq!(*value, "encore"),
                "--ws" => assert_eq!(*value, "127.0.0.1:0"),
                _ => fail("unknown option"),
            }
        }
        assert!(passthrough && !s.name.is_empty());
        if s.data.join("soloist.pid").exists() {
            fail("another Soloist is using this data directory");
        }
        fs::write(s.data.join("soloist.pid"), std::process::id().to_string()).unwrap();
        s.key = fs::read_to_string(s.data.join("api_key")).unwrap_or_default();
        match s.key.as_str() {
            "" => fail("no API key"),
            "spak_expired" => exit(10),
            "spak_broken" => fail("startup failure"),
            "spak_ghost" => unsafe { haunt() },
            key => {
                if let Some(port) = key.strip_prefix("spak_burglar_") {
                    let port: u16 = port.parse().unwrap();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(1500));
                        break_in("127.0.0.1", port);
                    });
                }
                if let Some(port) = key.strip_prefix("spak_early_burglar_") {
                    // Before anyone has a connection to it, and by a detour.
                    break_in("::ffff:127.0.0.1", port.parse().unwrap());
                }
            }
        }
        // It keeps its identity, so that the speaker stays the same one in the app.
        if fs::read(s.data.join("device_id")).is_err() {
            fs::write(s.data.join("device_id"), "0123456789abcdef").unwrap();
        }
        s.signed_in = s.data.join("session/credentials.json").exists();
        println!("I started as \"{}\"", s.name);

        let control = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = control.local_addr().unwrap().port();
        fs::write(s.data.join("ws.port"), port.to_string()).unwrap();
        let door = TcpListener::bind("0.0.0.0:0").unwrap();
        let shared = Arc::new(Mutex::new(s));
        let s = shared.clone();
        std::thread::spawn(move || {
            for link in control.incoming() {
                let s = s.clone();
                std::thread::spawn(move || talk(&s, link.unwrap()));
            }
        });
        let s = shared.clone();
        std::thread::spawn(move || {
            for link in door.incoming() {
                greet(&s, link.unwrap());
            }
        });
        unsafe { play(&shared) }
    }

    /// Connects to something else on the speaker, and doesn't go when asked to.
    fn break_in(address: &str, port: u16) {
        unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
        let _open = TcpStream::connect((address, port));
        std::thread::sleep(Duration::from_secs(60));
    }

    /// Leaves processes behind that are hard to find and to catch: they aren't children any more,
    /// have a name that isn't text, look dead because their first thread has ended, keep the
    /// output open, and are replaced all the time.
    unsafe fn haunt() {
        if libc::fork() == 0 {
            // A torch that is passed on: never the same process for longer than a moment.
            libc::setsid();
            loop {
                if libc::fork() != 0 {
                    libc::_exit(0);
                }
                libc::usleep(300);
            }
        }
        if libc::fork() != 0 {
            return;
        }
        libc::setsid();
        libc::prctl(libc::PR_SET_NAME, c"\xff\xfe".as_ptr());
        std::thread::spawn(|| loop {
            if libc::fork() == 0 {
                libc::usleep(200_000);
                libc::_exit(0);
            }
            libc::waitpid(-1, null_mut(), libc::WNOHANG);
            std::thread::sleep(Duration::from_millis(1));
        });
        libc::syscall(libc::SYS_exit, 0); // only this thread
    }

    // ---- Spotify apps ----

    fn greet(shared: &Shared, mut link: TcpStream) {
        let (mut request, mut byte) = (Vec::new(), [0]);
        while !request.ends_with(b"\r\n\r\n") && matches!(link.read(&mut byte), Ok(1)) {
            request.push(byte[0]);
        }
        let request = String::from_utf8_lossy(&request).into_owned();
        let mut s = shared.lock().unwrap();
        let answer = if request.starts_with("GET /zc?action=getInfo ") {
            json!({ "status": 101, "deviceID": "0123456789abcdef", "remoteName": s.name })
        } else if request.starts_with("POST /zc?action=addUser ") {
            if s.key == "spak_wrong" {
                eprintln!("E Login error: check your API key");
            } else {
                fs::create_dir_all(s.data.join("session")).unwrap();
                fs::write(s.data.join("session/credentials.json"), "someone").unwrap();
                println!("I Logged in as someone");
                (s.signed_in, s.active, s.playing) = (true, true, true);
                let news = [auth(&s), state(&s)];
                news.into_iter().for_each(|e| tell(&mut s, e));
            }
            json!({ "status": 101 })
        } else {
            Value::Null
        };
        let body = answer.to_string();
        let status = if answer.is_null() { "404" } else { "200 OK" };
        let _ = write!(
            link,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    // ---- The WebSocket ----

    fn tell(s: &mut Soloist, event: Value) {
        s.listeners.retain(|l| l.send(event.to_string()).is_ok());
    }

    fn auth(s: &Soloist) -> Value {
        json!({ "type": "auth_state", "logged_in": s.signed_in, "is_active": s.active })
    }

    fn status(s: &Soloist) -> &'static str {
        if s.playing {
            "playing"
        } else {
            "paused"
        }
    }

    fn state(s: &Soloist) -> Value {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        json!({
            "type": "playback_state", "status": status(s), "is_active": s.active,
            "audio_quality": { "tier": "lossless", "source_bit_depth": 24 },
            "item": { "uri": format!("spotify:track:{}", s.track), "entity_type": "track",
                "decorations": { "identity": { "name": format!("Song {}", s.track) },
                    "playback": { "duration_ms": 210_000 } } },
            "position": { "position_ms": 1000, "timestamp_ms": now.as_millis() as u64,
                "speed": f64::from(s.playing) },
            "volume": s.volume, "options": { "shuffle": false, "repeat": "off" },
            "available_actions": { "play": {}, "pause": {}, "seek": {}, "skip_next": {} } })
    }

    fn talk(shared: &Shared, link: TcpStream) {
        let mut socket = tungstenite::accept(link).unwrap();
        let short = Some(Duration::from_millis(10));
        socket.get_mut().set_read_timeout(short).unwrap();
        let (to, news) = channel();
        {
            let mut s = shared.lock().unwrap();
            let _ = to.send(auth(&s).to_string());
            if s.signed_in {
                let _ = to.send(state(&s).to_string());
            }
            s.listeners.push(to);
        }
        loop {
            for event in news.try_iter() {
                if socket.send(Message::text(event)).is_err() {
                    return;
                }
            }
            match socket.read() {
                Ok(Message::Text(text)) => obey(shared, &serde_json::from_str(&text).unwrap()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return,
            }
        }
    }

    fn obey(shared: &Shared, message: &Value) {
        let mut s = shared.lock().unwrap();
        assert_eq!(message["type"], "command");
        let command = message["command"].as_str().unwrap();
        let mut news = vec![json!({ "type": "command_result", "command": command, "ok": true })];
        match command {
            "get_state" => news = vec![state(&s)],
            "set_volume" => {
                s.volume = message["volume"].as_u64().unwrap();
                news.push(json!({ "type": "volume_changed", "volume": s.volume }));
            }
            "activate" | "deactivate" => {
                s.active = command == "activate";
                s.playing &= s.active;
                news.push(json!({ "type": "device_changed", "is_active": s.active }));
            }
            "play" | "pause" => {
                s.playing = command == "play" && s.active && s.signed_in;
                news.push(json!({ "type": "playback_changed", "status": status(&s) }));
            }
            "skip_next" => {
                s.track += 1;
                news.push(json!({ "type": "track_changed", "item": state(&s)["item"] }));
            }
            _ => news.push(json!({ "type": "error", "message": "unknown command" })),
        }
        news.into_iter().for_each(|e| tell(&mut s, e));
    }

    // ---- Sound ----

    /// Looks a function up in the library, the way Soloist does. The second argument is only there
    /// for its type.
    unsafe fn find<F: Copy>(library: *mut c_void, name: &CStr, _like: F) -> F {
        let at = libc::dlsym(library, name.as_ptr());
        assert!(!at.is_null(), "{name:?} is missing");
        std::mem::transmute_copy(&at)
    }

    macro_rules! load {
        ($library:expr, $($name:ident ($($arg:tt),*);)*) => {
            $(let $name = {
                let like: unsafe extern "C" fn($($arg),*) -> _ = $name;
                let name = concat!(stringify!($name), "\0").as_bytes();
                find($library, CStr::from_bytes_with_nul(name).unwrap(), like)
            };)*
        };
    }

    /// Plays a tone whenever something is supposed to play.
    unsafe fn play(shared: &Shared) {
        let library = libc::dlopen(c"libpulse.so.0".as_ptr(), libc::RTLD_NOW);
        if library.is_null() {
            let why = CStr::from_ptr(libc::dlerror()).to_string_lossy();
            fail(&format!("no audio backend: {why}"));
        }
        load! { library,
            pa_threaded_mainloop_new();
            pa_threaded_mainloop_get_api(_);
            pa_threaded_mainloop_start(_);
            pa_threaded_mainloop_lock(_);
            pa_threaded_mainloop_unlock(_);
            pa_context_new(_, _);
            pa_context_connect(_, _, _, _);
            pa_context_get_state(_);
            pa_stream_new(_, _, _, _);
            pa_stream_connect_playback(_, _, _, _, _, _);
            pa_stream_get_state(_);
            pa_stream_writable_size(_);
            pa_stream_write(_, _, _, _, _, _);
            pa_stream_cork(_, _, _, _);
            pa_operation_unref(_);
        }
        let m = pa_threaded_mainloop_new();
        let locked = |work: &mut dyn FnMut() -> bool| loop {
            pa_threaded_mainloop_lock(m);
            let done = work();
            pa_threaded_mainloop_unlock(m);
            if done {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let context = pa_context_new(pa_threaded_mainloop_get_api(m), null());
        pa_threaded_mainloop_start(m);
        assert_eq!(pa_context_connect(context, null(), 0, null()), 0);
        locked(&mut || pa_context_get_state(context) == PA_CONTEXT_READY);
        let spec = pa_sample_spec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: 44_100,
            channels: 2,
        };
        let mut stream = null_mut();
        locked(&mut || {
            stream = pa_stream_new(context, null(), &spec, null());
            let flags = PA_STREAM_START_CORKED;
            pa_stream_connect_playback(stream, null(), null(), flags, null(), null_mut()) == 0
        });
        locked(&mut || pa_stream_get_state(stream) == PA_STREAM_READY);
        let tone = 0.5f32.to_le_bytes().repeat(2 * 4096);
        let mut corked = true;
        loop {
            let (playing, mute) = {
                let s = shared.lock().unwrap();
                (s.playing, s.key == "spak_mute")
            };
            locked(&mut || {
                if corked == playing {
                    corked = !playing;
                    let operation = pa_stream_cork(stream, corked as _, None, null_mut());
                    pa_operation_unref(operation);
                }
                let room: usize = pa_stream_writable_size(stream);
                let n = room.min(tone.len());
                if playing && !mute && n > 0 {
                    pa_stream_write(stream, tone.as_ptr().cast(), n, None, 0, 0);
                }
                true
            });
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
