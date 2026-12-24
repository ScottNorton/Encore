//! The microphone test on the Sound page. It shows how loud it is, and nothing else leaves the
//! speaker.

use super::microphone::{level, Microphone, Purpose};
use encore_common::protocol::ServerMsg;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::time::{sleep_until, Instant};

/// Dashboards that show it ask again every five seconds. Without that, one that was closed in the
/// middle would leave the microphones on. It also brings the test back for the others after one of
/// them has stopped it.
const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 20_000 });

/// `wanted` says when someone starts or stops it.
pub async fn run(
    microphone: Microphone,
    mut wanted: mpsc::Receiver<bool>,
    dashboards: broadcast::Sender<String>,
) {
    while let Some(start) = wanted.recv().await {
        if !start {
            continue;
        }
        let mut listening = microphone.listen(Purpose::LevelTest);
        let mut until = Instant::now() + PATIENCE;
        loop {
            tokio::select! {
                biased;
                again = wanted.recv() => {
                    if again != Some(true) {
                        break;
                    }
                    until = Instant::now() + PATIENCE;
                }
                () = sleep_until(until) => break,
                heard = listening.next() => {
                    let Some(heard) = heard else { break };
                    let (left_rms, left_peak) = level(&heard.far);
                    let (right_rms, right_peak) = level(&heard.near);
                    let levels = ServerMsg::MicLevels {
                        left_rms,
                        right_rms,
                        left_peak,
                        right_peak,
                    };
                    let _ = dashboards.send(serde_json::to_string(&levels).unwrap_or_default());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::microphone::tests::sound;
    use super::*;
    use tokio::time::sleep;

    #[tokio::test]
    async fn it_ends_when_nobody_watches_any_more() {
        let microphone = Microphone::default();
        let (dashboards, mut news) = broadcast::channel(8);
        let (want, wanted) = mpsc::channel(8);
        tokio::spawn(run(microphone.clone(), wanted, dashboards));
        let becomes = async |on: bool| {
            let start = Instant::now();
            while microphone.is_needed() != on {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "never became {on}"
                );
                sleep(Duration::from_millis(5)).await;
            }
            start.elapsed()
        };
        assert!(!microphone.is_needed());

        want.send(true).await.unwrap();
        becomes(true).await;
        microphone.hear(sound(&[16384; 4]));
        let levels = news.recv().await.unwrap();
        assert!(
            levels.contains("MicLevels") && levels.contains("0.5"),
            "{levels}"
        );
        want.send(false).await.unwrap();
        assert!(becomes(false).await < PATIENCE, "someone has stopped it");

        // Asking again keeps it going, and then the tab is closed.
        want.send(true).await.unwrap();
        becomes(true).await;
        for _ in 0..6 {
            sleep(PATIENCE / 4).await;
            assert!(microphone.is_needed());
            want.send(true).await.unwrap();
        }
        becomes(false).await;
    }
}
