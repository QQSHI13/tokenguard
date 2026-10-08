//! Pluggable routing-engine support.
//!
//! Token Guard ships with a built-in proxy (`crate::proxy`). This module adds
//! an *external* routing engine — LiteLLM — behind the same app, for provider
//! breadth (100+ providers), fallbacks, and router features the built-in
//! proxy does not implement.
//!
//! Design rules:
//!
//! - **The engine holds no state.** It runs config-only (no Postgres, no
//!   Redis). All customer state — keys, budgets, usage — stays in Token
//!   Guard's SQLite database and the OS keychain. The engine is disposable.
//! - **Keys never touch disk.** The generated `config.yaml` references keys
//!   as `os.environ/<VAR>`; the supervisor injects the real values from the
//!   keychain into the child process environment at spawn time.
//! - **The engine is swappable.** Everything the app knows about the engine
//!   is [`EngineKind`], [`EngineStatus`], and the launch spec builders. If
//!   the engine ever needs forking or replacing (e.g. by the built-in proxy
//!   or a custom router), only this module changes.
//!
//! Request path (external engine mode):
//!
//! ```text
//! coding agent ──▶ Token Guard edge (auth, limits, cost logging)
//!                       │ master key from keychain
//!                       ▼
//!                LiteLLM engine (stateless router)
//!                       ▼
//!                providers…
//! ```

pub mod config_gen;
pub mod supervisor;

use crate::config::Provider;
use crate::secrets;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub use supervisor::{LaunchSpec, Supervisor};

/// Default TCP port for the external engine. Distinct from the built-in
/// proxy port (3742). TODO: persist an override in settings once the engine
/// gains its settings tab.
pub const ENGINE_DEFAULT_PORT: u16 = 4001;

/// Environment variable that carries the engine master key into the child
/// process. The generated config references it via `os.environ/`.
pub const MASTER_KEY_ENV: &str = "TG_LITELLM_MASTER_KEY";

/// Keychain entry name under which the engine master key is stored.
pub const MASTER_KEY_SECRET_NAME: &str = "engine-litellm-master";

/// Which routing engine handled traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    /// Token Guard's built-in axum proxy (always running).
    Native,
    /// External LiteLLM process managed by the supervisor.
    LiteLlm,
}

/// Lifecycle state of an engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineState {
    Stopped,
    Running,
    /// Process is alive but the health probe fails or times out.
    Unhealthy,
}

/// Status snapshot for the frontend.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineStatus {
    pub kind: EngineKind,
    pub state: EngineState,
    pub pid: Option<u32>,
    pub endpoint: Option<String>,
    pub detail: Option<String>,
}

/// How the external LiteLLM engine is launched.
#[derive(Debug, Clone)]
pub enum LiteLlmMode {
    /// `litellm` CLI on PATH (development machines).
    Python,
    /// Any prebuilt binary — the Rust `litellm-ai-gateway`, a PyInstaller
    /// build, or a Tauri sidecar once upstream ships one.
    Sidecar { program: PathBuf },
    /// Docker container (server / team installs). The image must expose the
    /// engine on its internal port 4000.
    Docker { image: String },
}

impl LiteLlmMode {
    /// Auto-detect a reasonable mode for this machine.
    ///
    /// Preference: a sidecar binary shipped next to the executable, then the
    /// `litellm` CLI on PATH, then Docker. Resolution is lazy — the spec is
    /// only validated when the engine actually starts.
    pub fn detect() -> Self {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                for name in ["litellm-ai-gateway", "litellm"] {
                    let p = dir.join(name);
                    if p.is_file() {
                        return Self::Sidecar { program: p };
                    }
                }
            }
        }
        if which_exists("litellm") {
            return Self::Python;
        }
        Self::Docker {
            image: "ghcr.io/berriai/litellm:main-stable".to_string(),
        }
    }
}

fn which_exists(program: &str) -> bool {
    let path = match std::env::var_os("PATH") {
        Some(p) => p,
        None => return false,
    };
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .any(|p| p.is_file())
}

/// Build the launch spec for the engine on `port`, reading its config from
/// `config_path`, with the given environment (master key + provider keys).
pub fn litellm_launch_spec(
    mode: &LiteLlmMode,
    config_path: &Path,
    port: u16,
    env: BTreeMap<String, String>,
) -> LaunchSpec {
    let cfg = config_path.display().to_string();
    let endpoint = format!("http://127.0.0.1:{port}/v1");
    let health_url = format!("http://127.0.0.1:{port}/health/liveliness");
    match mode {
        LiteLlmMode::Python => LaunchSpec {
            label: "litellm-python".into(),
            program: "litellm".into(),
            args: vec![
                "--config".into(),
                cfg,
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                port.to_string(),
            ],
            env,
            endpoint,
            health_url,
        },
        LiteLlmMode::Sidecar { program } => LaunchSpec {
            label: "litellm-sidecar".into(),
            program: program.display().to_string(),
            args: vec![
                "--config".into(),
                cfg,
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                port.to_string(),
            ],
            env,
            endpoint,
            health_url,
        },
        LiteLlmMode::Docker { image } => {
            let mut args = vec![
                "run".to_string(),
                "--rm".to_string(),
                "-p".to_string(),
                format!("{port}:4000"),
                "-v".to_string(),
                format!("{cfg}:/app/config.yaml:ro"),
            ];
            // Pass each env var through to the container (`-e NAME` forwards
            // the host value of NAME).
            for name in env.keys() {
                args.push("-e".into());
                args.push(name.clone());
            }
            args.extend([
                image.clone(),
                "--config".into(),
                "/app/config.yaml".into(),
                "--host".into(),
                "0.0.0.0".into(),
                "--port".into(),
                "4000".into(),
            ]);
            LaunchSpec {
                label: "litellm-docker".into(),
                program: "docker".into(),
                args,
                env,
                endpoint,
                health_url,
            }
        }
    }
}

/// Return the stored master key, creating (and keychain-storing) one on
/// first use. The key never touches disk outside the OS keychain.
pub fn ensure_master_key() -> Result<String, String> {
    if let Some(existing) = secrets::get_optional(MASTER_KEY_SECRET_NAME)? {
        return Ok(existing);
    }
    let bytes: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    let key = format!("sk-tg-eng-{}", hex::encode(bytes));
    secrets::set(MASTER_KEY_SECRET_NAME, &key)?;
    tracing::info!("generated new engine master key (stored in OS keychain)");
    Ok(key)
}

/// Resolve each provider's key from the keychain into child-process env vars.
/// Returns the env map plus the names of providers that expose models but
/// have no stored key (those deployments will fail upstream until a key is
/// added, so callers should surface the list).
pub fn collect_provider_env(providers: &[Provider]) -> (BTreeMap<String, String>, Vec<String>) {
    let mut env = BTreeMap::new();
    let mut missing = Vec::new();
    for p in providers {
        if p.models.is_empty() {
            continue;
        }
        match secrets::get_optional(&p.name) {
            Ok(Some(key)) => {
                env.insert(config_gen::provider_key_env(&p.name), key);
            }
            _ => missing.push(p.name.clone()),
        }
    }
    (env, missing)
}

/// Process-wide supervisor (one external engine at a time).
pub fn supervisor() -> &'static Supervisor {
    static SUPERVISOR: OnceLock<Supervisor> = OnceLock::new();
    SUPERVISOR.get_or_init(Supervisor::new)
}

/// Current status of the external engine.
pub async fn status(client: &reqwest::Client) -> EngineStatus {
    supervisor().status(client, EngineKind::LiteLlm).await
}

/// Generate the engine config from `providers`, write it under
/// `<data_dir>/engine/litellm.yaml`, and spawn the engine.
pub async fn start(
    providers: &[Provider],
    data_dir: &Path,
    client: &reqwest::Client,
) -> Result<EngineStatus, String> {
    if supervisor().is_running() {
        return Err("engine already running".to_string());
    }
    let master_key = ensure_master_key()?;
    let (mut env, missing) = collect_provider_env(providers);
    if !missing.is_empty() {
        tracing::warn!(
            "engine: providers with models but no stored key (their deployments will fail): {}",
            missing.join(", ")
        );
    }
    env.insert(MASTER_KEY_ENV.to_string(), master_key);

    let opts = config_gen::GenOptions {
        port: ENGINE_DEFAULT_PORT,
        ..config_gen::GenOptions::default()
    };
    let yaml = config_gen::generate_config(providers, &opts);
    if yaml.is_empty() {
        return Err("failed to serialize engine config".to_string());
    }
    let dir = data_dir.join("engine");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create engine dir: {e}"))?;
    let config_path = dir.join("litellm.yaml");
    std::fs::write(&config_path, &yaml).map_err(|e| format!("write engine config: {e}"))?;

    let mode = LiteLlmMode::detect();
    let spec = litellm_launch_spec(&mode, &config_path, ENGINE_DEFAULT_PORT, env);
    supervisor().spawn(&spec).await?;
    Ok(supervisor().status(client, EngineKind::LiteLlm).await)
}

/// Stop the external engine. Idempotent.
pub async fn stop(client: &reqwest::Client) -> EngineStatus {
    supervisor().stop().await;
    supervisor().status(client, EngineKind::LiteLlm).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_spec_python_has_config_and_port() {
        let spec = litellm_launch_spec(
            &LiteLlmMode::Python,
            Path::new("/tmp/x/litellm.yaml"),
            4001,
            BTreeMap::new(),
        );
        assert_eq!(spec.program, "litellm");
        assert!(spec
            .args
            .windows(2)
            .any(|w| w[0] == "--port" && w[1] == "4001"));
        assert_eq!(spec.endpoint, "http://127.0.0.1:4001/v1");
        assert!(spec.health_url.ends_with("/health/liveliness"));
    }

    #[test]
    fn launch_spec_docker_maps_env_and_port() {
        let mut env = BTreeMap::new();
        env.insert("TG_ENGINE_KEY_OPENAI".to_string(), "sk-test".to_string());
        env.insert("TG_LITELLM_MASTER_KEY".to_string(), "sk-master".to_string());
        let spec = litellm_launch_spec(
            &LiteLlmMode::Docker {
                image: "ghcr.io/berriai/litellm:main-stable".into(),
            },
            Path::new("/tmp/x/litellm.yaml"),
            4001,
            env,
        );
        assert!(spec
            .args
            .windows(2)
            .any(|w| w[0] == "-p" && w[1] == "4001:4000"));
        assert_eq!(
            spec.args.iter().filter(|a| *a == "-e").count(),
            2,
            "each env var forwarded"
        );
        assert!(spec.args.contains(&"/app/config.yaml".to_string()));
    }
}
