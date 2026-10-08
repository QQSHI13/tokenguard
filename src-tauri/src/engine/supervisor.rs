//! External engine process supervision: spawn, health probing, restart, stop.
//!
//! One [`Supervisor`] manages at most one child process at a time (the
//! external routing engine). The supervisor owns no configuration state — it
//! is handed a [`LaunchSpec`] by the caller. Because the engine is stateless
//! (config-only LiteLLM, no database), replacing or forking it later is a
//! config-generation change, not a migration.

use crate::engine::{EngineKind, EngineState, EngineStatus};
use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};

/// How long to wait for a single health probe before treating the engine as
/// unhealthy.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// Everything needed to launch one external engine process.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    /// Human-readable label used in logs, e.g. `litellm-sidecar`.
    pub label: String,
    pub program: String,
    pub args: Vec<String>,
    /// Environment for the child (provider keys + master key). Values come
    /// from the OS keychain at spawn time and are never persisted to disk.
    pub env: BTreeMap<String, String>,
    /// Base URL clients talk to, e.g. `http://127.0.0.1:4001/v1`.
    pub endpoint: String,
    /// URL probed for liveness, e.g. `http://127.0.0.1:4001/health/liveliness`.
    pub health_url: String,
}

/// Supervises at most one external engine process.
#[derive(Default)]
pub struct Supervisor {
    child: Mutex<Option<Child>>,
    started_at: Mutex<Option<Instant>>,
    endpoint: Mutex<Option<String>>,
    health_url: Mutex<Option<String>>,
}

impl Supervisor {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock<T>(guard: &Mutex<T>) -> MutexGuard<'_, T> {
        guard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// True if a child is alive. Reaps exited children so `Stopped` is
    /// reported promptly after a crash instead of after the next wait call.
    pub fn is_running(&self) -> bool {
        let mut guard = Self::lock(&self.child);
        let Some(child) = guard.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(_)) => {
                *guard = None;
                *Self::lock(&self.started_at) = None;
                false
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// PID of the supervised child, if any.
    pub fn pid(&self) -> Option<u32> {
        Self::lock(&self.child).as_ref().and_then(|c| c.id())
    }

    /// Spawn the engine. Fails if another engine is already running.
    pub async fn spawn(&self, spec: &LaunchSpec) -> Result<(), String> {
        if self.is_running() {
            return Err(format!("{}: engine already running", spec.label));
        }
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let child = cmd
            .spawn()
            .map_err(|e| format!("{}: failed to spawn {}: {e}", spec.label, spec.program))?;
        let pid = child.id();
        *Self::lock(&self.child) = Some(child);
        *Self::lock(&self.started_at) = Some(Instant::now());
        *Self::lock(&self.endpoint) = Some(spec.endpoint.clone());
        *Self::lock(&self.health_url) = Some(spec.health_url.clone());
        tracing::info!(
            label = %spec.label,
            pid = pid.map(|p| p.to_string()).as_deref().unwrap_or("?"),
            program = %spec.program,
            "engine spawned"
        );
        Ok(())
    }

    /// Kill the engine, if running. Idempotent.
    pub async fn stop(&self) {
        let mut child = Self::lock(&self.child).take();
        *Self::lock(&self.started_at) = None;
        *Self::lock(&self.endpoint) = None;
        *Self::lock(&self.health_url) = None;
        if let Some(c) = child.as_mut() {
            tracing::info!(
                pid = c.id().map(|p| p.to_string()).as_deref().unwrap_or("?"),
                "engine stopping"
            );
            let _ = c.kill().await;
        }
    }

    /// Stop then spawn. Kept tiny on purpose — crash loops and backoff belong
    /// to a later iteration, once the engine has an upgrade path wired in.
    pub async fn restart(&self, spec: &LaunchSpec) -> Result<(), String> {
        self.stop().await;
        self.spawn(spec).await
    }

    /// Probe a URL for liveness. Any HTTP response counts as alive: engines
    /// may return 401/404 on the probe path while still being fully healthy.
    pub async fn probe_health(client: &reqwest::Client, url: &str) -> bool {
        match client.get(url).timeout(HEALTH_TIMEOUT).send().await {
            Ok(_) => true,
            Err(e) => {
                tracing::debug!(url = %url, error = %e, "engine health probe failed");
                false
            }
        }
    }

    /// Combine process state and health probe into a reportable status.
    pub async fn status(&self, client: &reqwest::Client, kind: EngineKind) -> EngineStatus {
        if !self.is_running() {
            return EngineStatus {
                kind,
                state: EngineState::Stopped,
                pid: None,
                endpoint: None,
                detail: None,
            };
        }
        let endpoint = Self::lock(&self.endpoint).clone();
        let health_url = Self::lock(&self.health_url).clone();
        let state = match health_url.as_deref() {
            Some(url) if Supervisor::probe_health(client, url).await => EngineState::Running,
            Some(_) => EngineState::Unhealthy,
            None => EngineState::Running,
        };
        EngineStatus {
            kind,
            state,
            pid: self.pid(),
            endpoint,
            detail: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_supervisor_is_stopped() {
        let s = Supervisor::new();
        assert!(!s.is_running());
        assert_eq!(s.pid(), None);
    }

    #[tokio::test]
    async fn stop_without_child_is_idempotent() {
        let s = Supervisor::new();
        s.stop().await;
        assert!(!s.is_running());
    }

    #[tokio::test]
    async fn spawning_a_missing_binary_fails_cleanly() {
        let s = Supervisor::new();
        let spec = LaunchSpec {
            label: "test".into(),
            program: "definitely-not-a-real-binary-tokenguard-ci".into(),
            args: vec![],
            env: BTreeMap::new(),
            endpoint: "http://127.0.0.1:1/v1".into(),
            health_url: "http://127.0.0.1:1/health".into(),
        };
        assert!(s.spawn(&spec).await.is_err());
        assert!(!s.is_running());
    }
}
