//! A whole speaker, and others that only pretend to be some.

use super::peer::{GROUP_AUDIO_PORT, GROUP_PORT, MOST_PEERS};
use super::*;
use crate::plugin::settings::tests::Scratch;
use crate::subsystem::SubsystemHealth;
use encore_common::protocol::{BtAction, GroupStatus, ServerMsg};
use std::net::Ipv4Addr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};

/// Each speaker needs an address of its own.
fn address(n: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 1, n as u8)
}

/// Connects as speaker number `n`, and says something at once.
async fn join(n: usize, and_say: &GroupPacket) -> TcpStream {
    let hello = GroupPacket::PeerInfo {
        name: format!("a{n}\0Speaker {n}"),
        channel: ChannelAssignment::Stereo,
    };
    let mut data = wire::encode(&hello, 0);
    data.extend(wire::encode(and_say, 1));
    for _ in 0..100 {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind((address(n), 0).into()).unwrap();
        let there = (Ipv4Addr::LOCALHOST, GROUP_PORT).into();
        if let Ok(mut stream) = socket.connect(there).await {
            // Without an answer, that was the end of the last run.
            if stream.write_all(&data).await.is_ok() && stream.read_u8().await.is_ok() {
                return stream;
            }
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("nobody listens");
}

async fn has_hung_up(mut stream: TcpStream) -> bool {
    let all = async { while stream.read(&mut [0; 4096]).await.is_ok_and(|n| n > 0) {} };
    timeout(Duration::from_secs(5), all).await.is_ok()
}

/// Whether the clock is told to speaker number `n`.
async fn tells_the_time(n: usize) -> bool {
    let socket = UdpSocket::bind((address(n), 0)).await.unwrap();
    let question = wire::encode(&GroupPacket::ClockSyncReq { originate_us: 1 }, 0);
    let there = (Ipv4Addr::LOCALHOST, GROUP_AUDIO_PORT);
    socket.send_to(&question, there).await.unwrap();
    let answer = timeout(Duration::from_secs(1), socket.recv(&mut [0; 100])).await;
    matches!(answer, Ok(Ok(_)))
}

async fn until(news: &mut broadcast::Receiver<String>, is_so: impl Fn(&GroupStatus) -> bool) {
    let waiting = async {
        loop {
            match news.recv().await {
                Ok(json) => match serde_json::from_str(&json) {
                    Ok(ServerMsg::GroupStatus(status)) if is_so(&status) => return,
                    _ => {}
                },
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    };
    let waited = timeout(Duration::from_secs(10), waiting).await;
    waited.expect("the group didn't get there");
}

#[tokio::test]
async fn a_crowd_cant_take_over() {
    let settings = Scratch::new("group");
    let (level, volume) = watch::channel(50);
    let volume = Volume {
        level: volume,
        here: Arc::new(move |new| {
            level.send_replace(new);
        }),
        elsewhere: Arc::new(|_| {}),
    };
    let loudness = volume.level.clone();
    let (_commands, cmd_rx) = mpsc::channel(8);
    let mut group = GroupSubsystem::new(
        settings.0.clone(),
        volume,
        "m".into(),
        "Kitchen".into(),
        "Home".into(),
        ChannelAssignment::Stereo,
        true,
        MixerSlot::new(),
        MixerSlot::new(),
        Arc::default(),
        cmd_rx,
        Vec::new(),
        false,
    );
    let (ws, mut news) = broadcast::channel(256);
    group.set_ws_tx(ws);
    let (bluetooth, mut asked) = mpsc::channel(8);
    group.set_bt_cmd_tx(bluetooth);
    let (stop, _) = broadcast::channel(1);
    let context = || SubsystemContext {
        name: "group",
        shutdown: stop.subscribe(),
        health: Arc::new(SubsystemHealth::new()),
    };

    let crowd = async {
        let mut members = Vec::new();
        for n in 1..=MOST_PEERS {
            members.push(join(n, &GroupPacket::Heartbeat).await);
        }
        until(&mut news, |s| s.peers.len() == MOST_PEERS).await;
        assert!(tells_the_time(1).await);
        assert!(!tells_the_time(200).await, "that isn't a member");

        // One too many. What it says doesn't count either.
        let pair = GroupPacket::PlayPause {
            source: "group".into(),
            action: WAIT_FOR_PHONE.into(),
        };
        assert!(has_hung_up(join(100, &pair).await).await);
        // And one that is there already, but has another connection that counts.
        assert!(has_hung_up(join(2, &pair).await).await);
        assert!(asked.try_recv().is_err());

        // A member can do it.
        let volume = GroupPacket::VolumeSync {
            master_volume: 20,
            originator: "a1".into(),
        };
        // But nobody can make this speaker wait for one that doesn't exist.
        let ghost = GroupPacket::ElectionResult {
            election_id: 1,
            winner_id: "ghost".into(),
            source: "elected".into(),
        };
        for said in [&ghost, &pair, &volume] {
            members[0].write_all(&wire::encode(said, 2)).await.unwrap();
        }
        let request = timeout(Duration::from_secs(5), asked.recv()).await.unwrap();
        assert!(matches!(request, Some(BtAction::TogglePairing)));

        // There is room again when one leaves.
        members.pop();
        until(&mut news, |s| s.peers.len() < MOST_PEERS).await;
        members.push(join(100, &GroupPacket::Heartbeat).await);
        let is_back = |s: &GroupStatus| s.peers.iter().any(|p| p.peer_id == "a100");
        until(&mut news, |s| is_back(s) && s.role == "standalone").await;
        assert_eq!(*loudness.borrow(), 20);
        stop.send(()).unwrap();
    };
    let (ended, ()) = tokio::join!(group.run(context()), crowd);
    ended.unwrap();

    // The ports are free again when it is started again.
    let again = async {
        join(1, &GroupPacket::Heartbeat).await;
        stop.send(()).unwrap();
    };
    let (ended, ()) = tokio::join!(group.run(context()), again);
    ended.unwrap();

    // While groups are off, nobody else gets the ports, and nobody gets in.
    let off = async {
        let (tx, rx) = mpsc::channel(8);
        group.enabled = false;
        group.cmd_rx = rx;
        let running = group.run(context());
        let trying = async {
            sleep(Duration::from_millis(300)).await;
            let here = Ipv4Addr::LOCALHOST;
            for _ in 0..2 {
                let caller = TcpStream::connect((here, GROUP_PORT)).await.unwrap();
                assert!(has_hung_up(caller).await);
            }
            assert!(UdpSocket::bind((here, GROUP_AUDIO_PORT)).await.is_err());
            // Not even for those who say that they would share it.
            #[cfg(target_os = "linux")]
            {
                let other = TcpSocket::new_v4().unwrap();
                other.set_reuseaddr(true).unwrap();
                assert!(other.bind((here, GROUP_PORT).into()).is_err());
            }
            tx.send(GroupCmd::SetEnabled(true)).await.unwrap();
            join(1, &GroupPacket::Heartbeat).await;
            stop.send(()).unwrap();
        };
        tokio::join!(running, trying).0
    };
    off.await.unwrap();
}
