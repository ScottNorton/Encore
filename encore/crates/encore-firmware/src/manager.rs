//! Subsystem lifecycle manager.
//!
//! Runs each subsystem in a supervised task with automatic restart (up to
//! MAX_RESTARTS, then only if it asks for a second chance), crash logging, debug mode (hold/trace), and health
//! telemetry broadcast.

use crate::debugger::{DebugModes, CRASH_LOG};
use crate::subsystem::{Subsystem, SubsystemContext, SubsystemHealth};
use encore_common::protocol::{CrashSummary, DebugMode, SubsystemSnapshot, SubsystemState};
use futures::FutureExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Notify};
use tracing::{error, info, warn};

const MAX_RESTARTS: u8 = 3;
const RESTART_DELAY: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 1000 });
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Starts subsystems again when somebody asks for it. It only knows those that can do that.
#[derive(Clone, Default)]
pub struct Restarts(HashMap<&'static str, Arc<Notify>>);

impl Restarts {
    /// Returns whether the subsystem can be started again.
    pub fn ask(&self, name: &str) -> bool {
        let asked = self.0.get(name);
        if let Some(asked) = asked {
            asked.notify_one();
        }
        asked.is_some()
    }
}

pub struct SubsystemManager {
    shutdown_tx: broadcast::Sender<()>,
    status_tx: mpsc::Sender<SubsystemSnapshot>,
    status_rx: mpsc::Receiver<SubsystemSnapshot>,
    handles: Vec<tokio::task::JoinHandle<()>>,
    debug_modes: Arc<DebugModes>,
    /// Tracked subsystem health handles for periodic status broadcasting
    health_handles: Vec<(&'static str, Arc<SubsystemHealth>)>,
    restarts: Restarts,
    /// WebSocket broadcast for real-time crash notifications
    ws_tx: Option<broadcast::Sender<String>>,
}

impl SubsystemManager {
    pub fn new() -> Self {
        let (shutdown_tx, _) = broadcast::channel(1);
        let (status_tx, status_rx) = mpsc::channel(256);
        Self {
            shutdown_tx,
            status_tx,
            status_rx,
            handles: Vec::new(),
            debug_modes: Arc::new(DebugModes::new()),
            health_handles: Vec::new(),
            restarts: Restarts::default(),
            ws_tx: None,
        }
    }

    /// Set the WebSocket broadcast channel for real-time crash notifications.
    pub fn set_ws_tx(&mut self, tx: broadcast::Sender<String>) {
        self.ws_tx = Some(tx);
    }

    /// Register and start a subsystem. Returns its health handle.
    pub fn start(&mut self, mut subsystem: Box<dyn Subsystem>) -> Arc<SubsystemHealth> {
        let health = Arc::new(SubsystemHealth::new());
        let health_clone = health.clone();
        let shutdown_tx = self.shutdown_tx.clone();
        let name = subsystem.name();
        let is_vital = subsystem.is_vital();
        let debug_modes = self.debug_modes.clone();
        let ws_tx = self.ws_tx.clone();
        let can_restart = subsystem.can_restart();
        let asked = Arc::new(Notify::new());
        if can_restart {
            self.restarts.0.insert(name, asked.clone());
        }

        // Track for periodic status broadcasting
        self.health_handles.push((name, health.clone()));

        let handle = tokio::spawn(async move {
            let mut restarts: u8 = 0;
            let max = if is_vital { u8::MAX } else { MAX_RESTARTS };

            let mut shutdown = shutdown_tx.subscribe();

            loop {
                // Whoever has asked for a start so far gets it now.
                let _ = asked.notified().now_or_never();
                // It may be told to stop without the others.
                let (stop, stopped) = broadcast::channel(1);
                let ctx = SubsystemContext {
                    name,
                    shutdown: stopped,
                    health: health_clone.clone(),
                };

                health_clone.set_state(SubsystemState::Running);
                info!("[{}] starting (attempt {})", name, restarts + 1);

                let (mut again, mut is_over) = (false, false);
                let result = {
                    let run = std::panic::AssertUnwindSafe(subsystem.run(ctx)).catch_unwind();
                    tokio::pin!(run);
                    let ended = tokio::select! {
                        result = &mut run => Some(result),
                        _ = shutdown.recv() => {
                            is_over = true;
                            None
                        }
                        () = asked.notified() => {
                            again = true;
                            None
                        }
                    };
                    match ended {
                        Some(result) => result,
                        None => {
                            let _ = stop.send(());
                            let ended = tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut run).await;
                            ended.unwrap_or_else(|_| {
                                warn!("[{}] doesn't stop, so it is stopped", name);
                                Ok(Ok(()))
                            })
                        }
                    }
                };
                if is_over {
                    match result {
                        Ok(Ok(())) => info!("[{}] exited cleanly", name),
                        _ => warn!("[{}] failed while it was stopping", name),
                    }
                    health_clone.set_state(SubsystemState::Stopped);
                    break;
                }
                if again {
                    info!("[{}] starting again, because somebody asked for it", name);
                    health_clone.set_state(SubsystemState::Starting);
                    restarts = 0;
                    continue;
                }

                let error_msg = match &result {
                    Ok(Ok(())) => {
                        info!("[{}] exited cleanly", name);
                        health_clone.set_state(SubsystemState::Stopped);
                        tokio::select! {
                            _ = shutdown.recv() => break,
                            () = asked.notified() => continue,
                        }
                    }
                    Ok(Err(e)) => {
                        let msg = format!("{:#}", e);
                        error!("[{}] error: {}", name, msg);
                        msg
                    }
                    Err(panic) => {
                        let msg = panic
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_else(|| "unknown panic".to_string());
                        error!("[{}] PANIC: {}", name, msg);
                        msg
                    }
                };

                // Record crash
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let crash = CrashSummary {
                    subsystem: name.to_string(),
                    message: error_msg,
                    backtrace: String::new(), // Full backtrace capture is expensive on ARM
                    timestamp_secs: timestamp,
                    restart_count: restarts + 1,
                };
                CRASH_LOG.record(crash.clone());

                // Broadcast to dashboard
                if let Some(ref ws) = ws_tx {
                    let msg = encore_common::protocol::ServerMsg::CrashReport(crash);
                    if let Ok(json) = serde_json::to_string(&msg) {
                        let _ = ws.send(json);
                    }
                }

                restarts += 1;
                health_clone
                    .restart_count
                    .store(restarts, std::sync::atomic::Ordering::Relaxed);

                // Check for Hold mode — freeze subsystem for dashboard inspection
                if debug_modes.get(name) == DebugMode::Hold {
                    info!(
                        "[{}] debug mode is Hold — subsystem frozen for inspection",
                        name
                    );
                    health_clone.set_state(SubsystemState::Held);
                    // Not again by itself, but when somebody asks for it
                    tokio::select! {
                        _ = shutdown.recv() => break,
                        () = asked.notified() => restarts = 0,
                    }
                    continue;
                }

                if restarts >= max {
                    error!(
                        "[{}] max restarts ({}) reached -- marking degraded",
                        name, max
                    );
                    health_clone.set_state(SubsystemState::Degraded);
                    tokio::select! {
                        _ = subsystem.second_chance() => restarts = 0,
                        () = asked.notified() => restarts = 0,
                        _ = shutdown.recv() => break,
                    }
                    continue;
                }

                warn!("[{}] restarting in {:?}...", name, RESTART_DELAY);
                health_clone.set_state(SubsystemState::Starting);
                tokio::time::sleep(RESTART_DELAY).await;
            }
        });

        self.handles.push(handle);
        health
    }

    /// Broadcast shutdown signal and wait for all subsystems to exit
    pub async fn shutdown(self) {
        info!("Shutting down all subsystems...");
        let _ = self.shutdown_tx.send(());

        for handle in self.handles {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, handle).await;
        }
        info!("All subsystems stopped");
    }

    /// Take the status receiver (for the web server to consume).
    /// The sender remains unchanged so the broadcaster can use it.
    pub fn take_status_rx(&mut self) -> mpsc::Receiver<SubsystemSnapshot> {
        let (_dummy_tx, dummy_rx) = mpsc::channel(1);
        std::mem::replace(&mut self.status_rx, dummy_rx)
    }

    /// Spawn a 1Hz task that reads all subsystem health handles and sends
    /// `SubsystemSnapshot` messages through the status channel.
    /// Call this after all subsystems are started.
    pub fn start_status_broadcaster(&self) {
        let handles = self.health_handles.clone();
        let status_tx = self.status_tx.clone();
        let debug_modes = self.debug_modes.clone();
        let restarts = self.restarts.clone();
        let mut shutdown = self.shutdown_tx.subscribe();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        for (name, health) in &handles {
                            let state_u8 = health.state.load(std::sync::atomic::Ordering::Relaxed);
                            let state = SubsystemState::from_u8(state_u8);
                            let snap = SubsystemSnapshot {
                                name: name.to_string(),
                                state,
                                debug_mode: debug_modes.get(name),
                                restart_count: health.restart_count.load(std::sync::atomic::Ordering::Relaxed),
                                msg_count: health.msg_count.load(std::sync::atomic::Ordering::Relaxed),
                                can_restart: restarts.0.contains_key(name),
                                uptime_secs: health.started_at.elapsed().as_secs(),
                            };
                            let _ = status_tx.try_send(snap);
                        }
                    }
                    _ = shutdown.recv() => break,
                }
            }
        });
    }

    /// Get a clone of the shutdown sender (for signal handlers)
    pub fn shutdown_handle(&self) -> broadcast::Sender<()> {
        self.shutdown_tx.clone()
    }

    /// Call this after all subsystems are started.
    pub fn restarts(&self) -> Restarts {
        self.restarts.clone()
    }

    /// Get a handle to debug mode settings.
    pub fn debug_modes(&self) -> Arc<DebugModes> {
        self.debug_modes.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Broken {
        runs: Arc<AtomicU32>,
        again: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Subsystem for Broken {
        fn name(&self) -> &'static str {
            "broken"
        }

        fn can_restart(&self) -> bool {
            true
        }

        async fn run(&mut self, _: SubsystemContext) -> anyhow::Result<()> {
            self.runs.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("always")
        }

        async fn second_chance(&mut self) {
            self.again.notified().await
        }
    }

    #[tokio::test]
    async fn too_many_crashes_wait_for_a_second_chance() {
        let broken = Broken::default();
        let (runs, again) = (broken.runs.clone(), broken.again.clone());
        let mut manager = SubsystemManager::new();
        let health = manager.start(Box::new(broken));
        let has_given_up = || async {
            let degraded = SubsystemState::Degraded as u8;
            while health.state.load(Ordering::Relaxed) != degraded {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            runs.swap(0, Ordering::Relaxed)
        };
        assert_eq!(has_given_up().await, u32::from(MAX_RESTARTS));
        tokio::time::sleep(RESTART_DELAY * 4).await;
        assert_eq!(runs.load(Ordering::Relaxed), 0);

        again.notify_one();
        while runs.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        has_given_up().await;
        let ended = tokio::time::timeout(Duration::from_secs(2), manager.shutdown());
        ended.await.expect("it can be shut down while it waits");
    }

    /// Runs until it is told to stop, or not even then.
    struct Steady {
        name: &'static str,
        runs: Arc<AtomicU32>,
        can_restart: bool,
    }

    #[async_trait::async_trait]
    impl Subsystem for Steady {
        fn name(&self) -> &'static str {
            self.name
        }

        fn can_restart(&self) -> bool {
            self.can_restart
        }

        async fn run(&mut self, mut ctx: SubsystemContext) -> anyhow::Result<()> {
            self.runs.fetch_add(1, Ordering::Relaxed);
            let _ = ctx.shutdown.recv().await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn only_the_one_that_was_asked_for_starts_again() {
        let mut manager = SubsystemManager::new();
        let runs: Vec<_> = [("one", true), ("two", true), ("vital", false)]
            .into_iter()
            .map(|(name, can_restart)| {
                let runs = Arc::new(AtomicU32::new(0));
                manager.start(Box::new(Steady {
                    name,
                    runs: runs.clone(),
                    can_restart,
                }));
                runs
            })
            .collect();
        let restarts = manager.restarts();
        let count = || {
            let count = runs.iter().map(|r| r.load(Ordering::Relaxed));
            count.collect::<Vec<_>>()
        };
        let is = |expected: [u32; 3]| async move {
            for _ in 0..200 {
                if count() == expected {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("{:?} instead of {expected:?}", count());
        };
        is([1, 1, 1]).await;
        assert!(restarts.ask("one"));
        is([2, 1, 1]).await;
        assert!(!restarts.ask("vital") && !restarts.ask("nobody"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        is([2, 1, 1]).await;
        let ended = tokio::time::timeout(Duration::from_secs(2), manager.shutdown());
        ended.await.expect("everyone stops at once");
        is([2, 1, 1]).await;
    }

    #[tokio::test]
    async fn restarting_helps_after_too_many_crashes() {
        let broken = Broken::default();
        let runs = broken.runs.clone();
        let mut manager = SubsystemManager::new();
        let health = manager.start(Box::new(broken));
        let has_given_up = || async {
            while health.state.load(Ordering::Relaxed) != SubsystemState::Degraded as u8 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        has_given_up().await;
        runs.store(0, Ordering::Relaxed);
        assert!(manager.restarts().ask("broken"));
        while runs.load(Ordering::Relaxed) < u32::from(MAX_RESTARTS) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}
