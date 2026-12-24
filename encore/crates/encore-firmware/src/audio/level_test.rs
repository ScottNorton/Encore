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
/// How often to send how loud it is. Sending it takes far more work than measuring it.
const EVERY: Duration = Duration::from_millis(50);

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
        let mut next = Instant::now();
        // The loudest since the last time.
        let mut loudest = [0.0f32; 4];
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
                    let (far, near) = (level(&heard.far), level(&heard.near));
                    let now = [far.0, far.1, near.0, near.1];
                    loudest = std::array::from_fn(|i| loudest[i].max(now[i]));
                    if Instant::now() < next {
                        continue;
                    }
                    next = Instant::now() + EVERY;
                    let [left_rms, left_peak, right_rms, right_peak] = std::mem::take(&mut loudest);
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
        // A sound that is short isn't lost, but there is only one more message for all of them.
        for loudness in [100, 29491, 100] {
            microphone.hear(sound(&[loudness; 4]));
        }
        sleep(EVERY * 2).await;
        assert!(news.try_recv().is_err());
        microphone.hear(sound(&[100; 4]));
        let levels = news.recv().await.unwrap();
        assert!(
            levels.contains("0.89") && news.try_recv().is_err(),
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
