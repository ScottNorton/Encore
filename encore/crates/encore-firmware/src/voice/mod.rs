//! Shared voice satellite coordinator owning the single voice `MixerSlot`,
//! capture consumer, command channel, and `interruptible` flag.
//!
//! Runs either the ESPHome Native API satellite (`_esphomelib._tcp`, default
//! protocol) or the legacy Wyoming satellite (`_wyoming._tcp`), never both at
//! once. Keeps both TCP ports closed when disabled, suspended, or missing the
//! protocol's security prerequisite (Noise PSK for ESPHome, `allowed_ip` for
//! Wyoming).

pub mod audio;

#[cfg(target_os = "linux")]
use crate::audio::capture::CaptureConsumer;
#[cfg(target_os = "linux")]
use crate::audio::mixer::MixerSlot;
#[cfg(target_os = "linux")]
use crate::led::LedCmd;
#[cfg(target_os = "linux")]
use crate::subsystem::{Subsystem, SubsystemContext};
#[cfg(target_os = "linux")]
use crate::wakeword::VoiceCmd;
#[cfg(target_os = "linux")]
use anyhow::Result;
#[cfg(target_os = "linux")]
use encore_common::protocol::{ServerMsg, SubsystemState, VoiceStatus};
#[cfg(target_os = "linux")]
use std::net::Ipv4Addr;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use tokio::sync::{broadcast, mpsc};
#[cfg(target_os = "linux")]
use tracing::info;

/// Live runtime configuration shared between `VoiceSubsystem`, ESPHome, and Wyoming.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceRuntimeConfig {
    pub enabled: bool,
    pub protocol: String,
    pub device_name: String,
    pub wyoming_port: u16,
    pub esphome_port: u16,
    pub allowed_ip: Option<Ipv4Addr>,
    pub led_style: String,
    pub local_vad: bool,
}

#[cfg(target_os = "linux")]
impl VoiceRuntimeConfig {
    pub fn normalized_protocol(&self) -> &'static str {
        if self.protocol.eq_ignore_ascii_case("wyoming") {
            "wyoming"
        } else {
            "esphome"
        }
    }

    pub fn active_port(&self) -> u16 {
        if self.normalized_protocol() == "wyoming" {
            if self.wyoming_port == 0 {
                crate::wyoming::DEFAULT_PORT
            } else {
                self.wyoming_port
            }
        } else if self.esphome_port == 0 {
            crate::esphome::DEFAULT_PORT
        } else {
            self.esphome_port
        }
    }
}

/// Hardware and IPC resources exclusively owned by whichever voice protocol is active.
#[cfg(target_os = "linux")]
pub struct VoiceResources {
    pub slot: Arc<MixerSlot>,
    pub mic_rx: Option<CaptureConsumer>,
    pub cmd_rx: Option<mpsc::Receiver<VoiceSubsystemCmd>>,
    pub voice_cmd_tx: Option<mpsc::Sender<VoiceCmd>>,
    pub led_tx: Option<mpsc::Sender<LedCmd>>,
    pub vol_tx: Option<mpsc::Sender<u8>>,
    pub ws_tx: Option<broadcast::Sender<String>>,
    pub interruptible: Arc<AtomicBool>,
    pub current_volume: Arc<AtomicU8>,
}

/// Runtime commands sent to the voice subsystem from buttons, WebUI, REST API, or config saves.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub enum VoiceSubsystemCmd {
    /// Push-to-talk trigger (long-press top touch or WebUI "Talk" button).
    Trigger,
    /// Cancel an active TTS response or ringing timer alert on any button press.
    CancelAlert,
    /// Re-broadcast current `VoiceStatus` to connected WebUI clients.
    RequestStatus,
    /// Live-update voice configuration without rebooting.
    UpdateConfig(VoiceRuntimeConfig),
    /// Notify that `/lsync/encore/esphome_key` was generated, replaced, or removed.
    EsphomeKeyUpdated,
}

/// Exit signal returned by `run_esphome_loop` and `run_wyoming_loop`.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub enum VoiceLoopExit {
    Shutdown,
    Reload(VoiceRuntimeConfig),
}

/// Unified voice satellite subsystem managing mutual exclusion between ESPHome and Wyoming.
#[cfg(target_os = "linux")]
pub struct VoiceSubsystem {
    cfg: VoiceRuntimeConfig,
    slot: Arc<MixerSlot>,
    mic_rx: Option<CaptureConsumer>,
    cmd_rx: Option<mpsc::Receiver<VoiceSubsystemCmd>>,
    voice_cmd_tx: Option<mpsc::Sender<VoiceCmd>>,
    led_tx: Option<mpsc::Sender<LedCmd>>,
    vol_tx: Option<mpsc::Sender<u8>>,
    ws_tx: Option<broadcast::Sender<String>>,
    suspend_rx: Option<tokio::sync::watch::Receiver<bool>>,
    interruptible: Arc<AtomicBool>,
    current_volume: Arc<AtomicU8>,
    key_path: PathBuf,
}

#[cfg(target_os = "linux")]
impl VoiceSubsystem {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: VoiceRuntimeConfig,
        slot: Arc<MixerSlot>,
        mic_rx: Option<CaptureConsumer>,
        cmd_rx: Option<mpsc::Receiver<VoiceSubsystemCmd>>,
        voice_cmd_tx: Option<mpsc::Sender<VoiceCmd>>,
        led_tx: Option<mpsc::Sender<LedCmd>>,
        ws_tx: Option<broadcast::Sender<String>>,
        initial_volume: u8,
    ) -> Self {
        Self {
            cfg,
            slot,
            mic_rx,
            cmd_rx,
            voice_cmd_tx,
            led_tx,
            vol_tx: None,
            ws_tx,
            suspend_rx: None,
            interruptible: Arc::new(AtomicBool::new(false)),
            current_volume: Arc::new(AtomicU8::new(initial_volume.min(100))),
            key_path: PathBuf::from(crate::esphome::noise::DEFAULT_KEY_PATH),
        }
    }

    /// Forward volume updates requested via ESPHome's scoped `media_player` entity.
    pub fn set_vol_tx(&mut self, tx: mpsc::Sender<u8>) {
        self.vol_tx = Some(tx);
    }

    /// Set the suspend channel for group sync (follower mode pauses voice).
    pub fn set_suspend_rx(&mut self, rx: tokio::sync::watch::Receiver<bool>) {
        self.suspend_rx = Some(rx);
    }

    /// Override the Noise PSK file path (used by unit tests).
    #[cfg(test)]
    pub fn set_key_path(&mut self, path: PathBuf) {
        self.key_path = path;
    }

    /// Shared flag set while voice TTS or a timer alert is active.
    pub fn interruptible_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.interruptible)
    }

    fn broadcast_disabled_status(
        res: &VoiceResources,
        cfg: &VoiceRuntimeConfig,
        key_path: &std::path::Path,
        detail: &str,
    ) {
        res.interruptible.store(false, Ordering::Release);
        let (has_key, fp) = crate::esphome::noise::psk_status(key_path);
        if let Some(ref tx) = res.ws_tx {
            let msg = ServerMsg::VoiceStatus(VoiceStatus {
                protocol: cfg.normalized_protocol().to_string(),
                enabled: cfg.enabled,
                connected: false,
                state: "disabled".into(),
                port: cfg.active_port(),
                wake_word: String::new(),
                last_transcript: String::new(),
                led_style: audio::normalize_led_style(&cfg.led_style),
                local_vad: cfg.local_vad,
                esphome_has_key: has_key,
                esphome_key_fingerprint: fp,
                status_detail: detail.to_string(),
            });
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = tx.send(json);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[async_trait::async_trait]
impl Subsystem for VoiceSubsystem {
    /// Kept as `"wyoming"` so existing WebUI subsystem status badges keep working.
    fn name(&self) -> &'static str {
        "wyoming"
    }

    async fn run(&mut self, ctx: SubsystemContext) -> Result<()> {
        ctx.health.set_state(SubsystemState::Running);

        let (_dummy_tx, dummy_rx) = tokio::sync::watch::channel(false);
        let mut suspend_rx = self.suspend_rx.take().unwrap_or(dummy_rx);
        let mut suspended = *suspend_rx.borrow();
        let mut shutdown_rx = ctx.shutdown.resubscribe();

        let mut cfg = self.cfg.clone();
        let mut res = VoiceResources {
            slot: Arc::clone(&self.slot),
            mic_rx: self.mic_rx.take(),
            cmd_rx: self.cmd_rx.take(),
            voice_cmd_tx: self.voice_cmd_tx.take(),
            led_tx: self.led_tx.take(),
            vol_tx: self.vol_tx.take(),
            ws_tx: self.ws_tx.take(),
            interruptible: Arc::clone(&self.interruptible),
            current_volume: Arc::clone(&self.current_volume),
        };

        loop {
            if !cfg.enabled || suspended {
                let detail = if suspended {
                    "Suspended by group"
                } else {
                    "Disabled"
                };
                info!(
                    "Voice: idle (enabled={}, suspended={}, protocol={})",
                    cfg.enabled,
                    suspended,
                    cfg.normalized_protocol()
                );
                res.slot.set_active(false);
                res.slot.set_duck_requested(false);
                Self::broadcast_disabled_status(&res, &cfg, &self.key_path, detail);

                tokio::select! {
                    biased;
                    _ = shutdown_rx.recv() => break,
                    Ok(()) = suspend_rx.changed() => {
                        suspended = *suspend_rx.borrow_and_update();
                    }
                    cmd = async {
                        if let Some(ref mut rx) = res.cmd_rx {
                            rx.recv().await
                        } else {
                            std::future::pending().await
                        }
                    } => {
                        match cmd {
                            Some(VoiceSubsystemCmd::UpdateConfig(new_cfg)) => {
                                cfg = new_cfg;
                            }
                            Some(VoiceSubsystemCmd::EsphomeKeyUpdated | VoiceSubsystemCmd::RequestStatus) => {
                                Self::broadcast_disabled_status(&res, &cfg, &self.key_path, detail);
                            }
                            Some(VoiceSubsystemCmd::Trigger) => {
                                info!("Voice: PTT trigger ignored (disabled/suspended)");
                            }
                            Some(VoiceSubsystemCmd::CancelAlert) | None => {}
                        }
                    }
                }
                continue;
            }

            let exit = if cfg.normalized_protocol() == "wyoming" {
                crate::wyoming::run_wyoming_loop(
                    cfg.clone(),
                    &mut res,
                    &self.key_path,
                    &ctx,
                    &mut suspend_rx,
                    suspended,
                )
                .await
            } else {
                crate::esphome::run_esphome_loop(
                    cfg.clone(),
                    &mut res,
                    &self.key_path,
                    &ctx,
                    &mut suspend_rx,
                    suspended,
                )
                .await
            };

            suspended = *suspend_rx.borrow();
            match exit {
                VoiceLoopExit::Shutdown => break,
                VoiceLoopExit::Reload(new_cfg) => {
                    cfg = new_cfg;
                }
            }
        }

        // Restore owned resources cleanly on exit.
        self.cfg = cfg;
        self.mic_rx = res.mic_rx;
        self.cmd_rx = res.cmd_rx;
        self.voice_cmd_tx = res.voice_cmd_tx;
        self.led_tx = res.led_tx;
        self.vol_tx = res.vol_tx;
        self.ws_tx = res.ws_tx;
        res.interruptible.store(false, Ordering::Release);
        res.slot.set_active(false);
        res.slot.set_duck_requested(false);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::subsystem::SubsystemHealth;
    use std::time::Duration;
    use tokio::net::{TcpListener, TcpStream};

    async fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    }

    async fn wait_port(port: u16, expect_open: bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let open = TcpStream::connect(("127.0.0.1", port)).await.is_ok();
            if open == expect_open {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("expected port {port} open={expect_open}, got open={open}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn voice_subsystem_enforces_mutual_exclusion_and_prerequisites() {
        let dir = std::env::temp_dir().join("encore_test_voice_mutex");
        std::fs::remove_dir_all(&dir).ok();
        let key_path = dir.join("esphome_key");

        let esp_port = free_port().await;
        let wy_port = free_port().await;
        assert_ne!(esp_port, wy_port);

        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(4);

        let mut cfg = VoiceRuntimeConfig {
            enabled: false,
            protocol: "esphome".into(),
            device_name: "Test Invoke".into(),
            wyoming_port: wy_port,
            esphome_port: esp_port,
            allowed_ip: None,
            led_style: "stock".into(),
            local_vad: true,
        };

        let mut sub = VoiceSubsystem::new(
            cfg.clone(),
            MixerSlot::new(),
            None,
            Some(cmd_rx),
            None,
            None,
            None,
            50,
        );
        sub.set_key_path(key_path.clone());

        let ctx = SubsystemContext {
            name: "wyoming",
            shutdown: shutdown_rx,
            health: Arc::new(SubsystemHealth::new()),
        };

        let task = tokio::spawn(async move { sub.run(ctx).await });

        // 1. Disabled -> neither port bound.
        wait_port(esp_port, false).await;
        wait_port(wy_port, false).await;

        // 2. ESPHome enabled without key -> both remain closed.
        cfg.enabled = true;
        cmd_tx
            .send(VoiceSubsystemCmd::UpdateConfig(cfg.clone()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        wait_port(esp_port, false).await;
        wait_port(wy_port, false).await;

        // 3. Generate key + notify -> ESPHome opens, Wyoming stays closed.
        crate::esphome::noise::generate_and_save_psk(&key_path).unwrap();
        cmd_tx
            .send(VoiceSubsystemCmd::EsphomeKeyUpdated)
            .await
            .unwrap();
        wait_port(esp_port, true).await;
        wait_port(wy_port, false).await;

        // 4. Switch to Wyoming without allowed_ip -> both ports closed.
        cfg.protocol = "wyoming".into();
        cfg.allowed_ip = None;
        cmd_tx
            .send(VoiceSubsystemCmd::UpdateConfig(cfg.clone()))
            .await
            .unwrap();
        wait_port(esp_port, false).await;
        wait_port(wy_port, false).await;

        // 5. Set Wyoming allowed_ip -> Wyoming opens, ESPHome stays closed.
        cfg.allowed_ip = Some(Ipv4Addr::LOCALHOST);
        cmd_tx
            .send(VoiceSubsystemCmd::UpdateConfig(cfg.clone()))
            .await
            .unwrap();
        wait_port(wy_port, true).await;
        wait_port(esp_port, false).await;

        // 6. Disable -> both close again.
        cfg.enabled = false;
        cmd_tx
            .send(VoiceSubsystemCmd::UpdateConfig(cfg))
            .await
            .unwrap();
        wait_port(esp_port, false).await;
        wait_port(wy_port, false).await;

        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
