//! Tauri command handlers exposed to the frontend.

use crate::backend;
use crate::config::{
    Limit, LimitAction, LimitGroup, LimitGroupInput, LimitInput, LimitMetric, LimitPeriod,
    LimitScope, Project, ProjectInput, ProviderDto, ProviderInput,
};
use crate::db::{self, LogRow};
use crate::health::{self, ProviderHealth};
use crate::secrets;
use crate::state::AppState;
use rusqlite::params;
use std::net::IpAddr;
use std::sync::Arc;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_autostart::ManagerExt;

#[derive(Debug, serde::Serialize)]
pub struct SettingsDto {
    pub port: u16,
    pub budget: f64,
    pub paused: bool,
    pub proxy_url: String,
    pub provider_count: usize,
    pub auto_export_days: u32,
    pub auto_export_folder: Option<String>,
    pub webhook_url: Option<String>,
    pub auto_start: bool,
    pub log_retention_days: u32,
    pub expose_to_lan: bool,
    pub share_over_tailscale: bool,
    pub share_url: Option<String>,
    pub auto_update_interval_minutes: u32,
    pub onboarding_completed: bool,
}

#[derive(Debug, serde::Serialize)]
pub struct SpendDto {
    pub today: f64,
    pub budget: f64,
}

#[derive(Debug, serde::Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
}

#[derive(Debug, serde::Serialize)]
pub struct LimitStatusDto {
    pub limit: Limit,
    pub used: f64,
    pub ratio: f64,
}

#[derive(Debug, serde::Serialize)]
pub struct LimitGroupStatusDto {
    pub group: LimitGroup,
    pub used: f64,
    pub ratio: f64,
}

#[derive(Debug, serde::Serialize)]
pub struct LimitPreset {
    pub name: String,
    pub input: LimitInput,
}

#[tauri::command]
pub fn list_providers(state: State<'_, Arc<AppState>>) -> Result<Vec<ProviderDto>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    let providers = db::list_providers(&conn).map_err(|e| e.to_string())?;
    Ok(providers
        .into_iter()
        .map(|p| {
            let (api_key_set, key_error) = secrets::status(&p.name);
            let key_created_at = db::get_setting(&conn, &provider_key_setting_name(&p.name));
            ProviderDto {
                provider: p,
                api_key_set,
                key_error,
                key_created_at,
            }
        })
        .collect())
}

fn provider_key_setting_name(provider_name: &str) -> String {
    format!("provider_key_created_at:{provider_name}")
}

fn record_provider_key_time(
    conn: &rusqlite::Connection,
    provider_name: &str,
) -> Result<(), String> {
    db::set_setting(
        conn,
        &provider_key_setting_name(provider_name),
        &chrono::Utc::now().to_rfc3339(),
    )
    .map_err(|e| e.to_string())
}

fn validate_provider_input(input: &ProviderInput) -> Result<(), String> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err("provider name is required".into());
    }
    let base = input.base_url.trim();
    if base.is_empty() {
        return Err("provider base URL is required".into());
    }
    if reqwest::Url::parse(base).is_err() {
        return Err("provider base URL is not valid".into());
    }
    Ok(())
}

#[tauri::command]
pub fn add_provider(
    state: State<'_, Arc<AppState>>,
    input: ProviderInput,
) -> Result<ProviderDto, String> {
    validate_provider_input(&input)?;
    // Insert the DB row first; only persist the key once the row exists,
    // otherwise a failed insert (e.g. duplicate name) would overwrite the
    // existing provider's key in the keychain.
    let provider = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let id = db::insert_provider(&conn, &input).map_err(|e| e.to_string())?;
        let providers = db::list_providers(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        providers
            .into_iter()
            .find(|p| p.id == id)
            .ok_or("provider not found after insert")?
    };
    if !input.api_key.is_empty() {
        if let Err(e) = secrets::set(&input.name, &input.api_key) {
            // Roll back the row so a failed key write leaves nothing behind.
            if let Ok(conn) = state.inner().db.get() {
                let _ = db::delete_provider(&conn, provider.id);
            }
            return Err(e);
        }
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        record_provider_key_time(&conn, &input.name)?;
        drop(conn);
    }
    // reload config into memory
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.audit("provider_added", &format!("name={}", input.name));
    let (api_key_set, key_error) = secrets::status(&input.name);
    let key_created_at = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let ts = db::get_setting(&conn, &provider_key_setting_name(&input.name));
        drop(conn);
        ts
    };
    Ok(ProviderDto {
        provider,
        api_key_set,
        key_error,
        key_created_at,
    })
}

#[tauri::command]
pub fn delete_provider(state: State<'_, Arc<AppState>>, id: i64) -> Result<(), String> {
    // also wipe keychain entry (need provider name first)
    let name = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let providers = db::list_providers(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        providers
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone())
    };
    if let Some(ref name) = name {
        let _ = secrets::delete(name);
        {
            let conn = state.inner().db.get().map_err(|e| e.to_string())?;
            let _ = conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                rusqlite::params![provider_key_setting_name(name)],
            );
            drop(conn);
        }
    }
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::delete_provider(&conn, id).map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    if let Some(name) = name {
        state.audit("provider_deleted", &format!("name={name}"));
    }
    Ok(())
}

#[tauri::command]
pub fn keyring_selftest() -> String {
    crate::secrets::selftest()
}

#[tauri::command]
pub fn set_provider_key(
    state: State<'_, Arc<AppState>>,
    name: String,
    key: String,
) -> Result<(), String> {
    secrets::set(&name, &key)?;
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    record_provider_key_time(&conn, &name)?;
    Ok(())
}

/// Apply the keychain side of a provider update: explicit clear wins, then a
/// new key, then a key move on rename. The caller persists the DB change first
/// and reverts it when this fails, so DB and keychain never diverge.
fn migrate_provider_key(old_name: &str, input: &ProviderInput) -> Result<(), String> {
    if input.clear_key {
        let _ = secrets::delete(&input.name);
        if old_name != input.name {
            let _ = secrets::delete(old_name);
        }
    } else if !input.api_key.is_empty() {
        secrets::set(&input.name, &input.api_key)?;
        if old_name != input.name {
            let _ = secrets::delete(old_name);
        }
    } else if old_name != input.name {
        // No stored key is fine (nothing to move); any other error aborts so the
        // key is not stranded under the old name.
        if let Some(k) = secrets::get_optional(old_name)
            .map_err(|e| format!("could not read API key from keychain: {e}"))?
        {
            secrets::set(&input.name, &k)?;
            let _ = secrets::delete(old_name);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn update_provider(
    state: State<'_, Arc<AppState>>,
    id: i64,
    input: ProviderInput,
) -> Result<ProviderDto, String> {
    validate_provider_input(&input)?;
    // current provider, to handle rename + key move (and a possible revert)
    let old = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let providers = db::list_providers(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        providers
            .into_iter()
            .find(|p| p.id == id)
            .ok_or("provider not found")?
    };
    let old_name = old.name.clone();

    // DB update first: keychain changes only happen once it succeeded.
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::update_provider(&conn, id, &input).map_err(|e| e.to_string())?;
        drop(conn);
    }

    if let Err(e) = migrate_provider_key(&old_name, &input) {
        // Best-effort revert of the DB row so DB and keychain stay consistent.
        let revert = ProviderInput {
            name: old.name,
            base_url: old.base_url,
            format: old.format,
            auth: old.auth,
            api_key: String::new(),
            models: old.models,
            is_default: old.is_default,
            clear_key: false,
            fallback_provider_id: old.fallback_provider_id,
            extra_headers: old.extra_headers,
        };
        if let Ok(conn) = state.inner().db.get() {
            let _ = db::update_provider(&conn, id, &revert);
            if let Ok(new_cfg) = db::load_config(&conn) {
                if let Ok(mut cfg) = state.inner().config.write() {
                    *cfg = new_cfg;
                }
            }
        }
        return Err(e);
    }

    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        if input.clear_key {
            let _ = conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                rusqlite::params![provider_key_setting_name(&input.name)],
            );
            if old_name != input.name {
                let _ = conn.execute(
                    "DELETE FROM settings WHERE key = ?1",
                    rusqlite::params![provider_key_setting_name(&old_name)],
                );
            }
        } else if !input.api_key.is_empty() {
            record_provider_key_time(&conn, &input.name)?;
        } else if old_name != input.name {
            // Copy the original creation timestamp to the new provider name.
            if let Some(ts) = db::get_setting(&conn, &provider_key_setting_name(&old_name)) {
                db::set_setting(&conn, &provider_key_setting_name(&input.name), &ts)
                    .map_err(|e| e.to_string())?;
            }
            let _ = conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                rusqlite::params![provider_key_setting_name(&old_name)],
            );
        }
        drop(conn);
    }
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.audit(
        "provider_updated",
        &format!("id={id} old_name={old_name} new_name={}", input.name),
    );
    let p = {
        let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
        cfg.providers
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .ok_or("provider not found after update")?
    };
    let (api_key_set, key_error) = secrets::status(&input.name);
    let key_created_at = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let ts = db::get_setting(&conn, &provider_key_setting_name(&input.name));
        drop(conn);
        ts
    };
    Ok(ProviderDto {
        provider: p,
        api_key_set,
        key_error,
        key_created_at,
    })
}

/// The URL team members should point their clients at when sharing is on.
fn share_url(cfg: &crate::config::Config) -> Option<String> {
    if !cfg.share_over_tailscale {
        return None;
    }
    let mode = crate::share::detect_mode();
    crate::share::endpoint(&mode, cfg.port).into()
}

fn preferred_lan_ip() -> Option<String> {
    let interfaces = local_ip_address::list_afinet_netifas().ok()?;
    let mut candidates: Vec<(String, IpAddr)> = interfaces
        .into_iter()
        .filter_map(|(name, ip)| {
            if ip.is_loopback() || !matches!(ip, IpAddr::V4(_)) || is_likely_vpn_interface(&name) {
                return None;
            }
            Some((name, ip))
        })
        .collect();

    // Only RFC1918 private addresses are suitable for LAN exposure. Fail closed
    // (return None) if no private address is available, so the proxy URL falls
    // back to 127.0.0.1 instead of advertising a public IP.
    candidates.retain(|(_, ip)| is_private_lan(*ip));

    candidates.first().map(|(_, ip)| ip.to_string())
}

fn is_likely_vpn_interface(name: &str) -> bool {
    let name = name.to_lowercase();
    [
        // Generic tunnels
        "tun",
        "tap",
        "wg",
        "vpn",
        "ppp",
        "ipsec",
        "utun",
        // Common VPN protocols / products
        "wireguard",
        "openvpn",
        "sslvpn",
        "pptp",
        "l2tp",
        "sstp",
        "ikev2",
        // Commercial VPNs
        "nordlynx",
        "nordvpn",
        "expressvpn",
        "proton",
        "surfshark",
        "mullvad",
        "windscribe",
        "cyberghost",
        "pia",
        "private internet access",
        "hotspot shield",
        "tunnelbear",
        "perimeter 81",
        "hide.me",
        "torguard",
        "cloudflarewarp",
        "cloudflare warp",
        "warp",
        // Mesh/remote access
        "tailscale",
        "zerotier",
        "headscale",
        "nebula",
        "netbird",
        // Enterprise VPN clients
        "anyconnect",
        "cisco anyconnect",
        "fortissl",
        "forticlient",
        "globalprotect",
        "palo alto",
        "sonicwall",
        "netextender",
        "checkpoint",
        "f5 vpn",
        "big-ip",
        "juniper",
        "pulse secure",
        "citrix",
        "sophos",
        "openconnect",
        // Windows adapter names
        "tap-windows",
        "tap-win32",
        "wintun",
        "ndis",
        "virtual adapter",
    ]
    .iter()
    .any(|p| name.contains(p))
}

fn is_private_lan(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.is_private())
}

#[tauri::command]
pub fn get_settings(state: State<'_, Arc<AppState>>) -> Result<SettingsDto, String> {
    let onboarding_completed = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::get_setting(&conn, "onboarding_completed").as_deref() == Some("1")
    };
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    Ok(SettingsDto {
        port: cfg.port,
        budget: cfg.budget,
        paused: state
            .inner()
            .paused
            .load(std::sync::atomic::Ordering::Relaxed),
        proxy_url: if cfg.expose_to_lan {
            let host = preferred_lan_ip()
                .or_else(|| local_ip_address::local_ip().ok().map(|ip| ip.to_string()))
                .or_else(|| hostname::get().ok().and_then(|h| h.into_string().ok()))
                .unwrap_or_else(|| "127.0.0.1".to_string());
            format!("http://{host}:{}", cfg.port)
        } else {
            format!("http://127.0.0.1:{}", cfg.port)
        },
        provider_count: cfg.providers.len(),
        auto_export_days: cfg.auto_export_days,
        auto_export_folder: cfg.auto_export_folder.clone(),
        webhook_url: cfg.webhook_url.clone(),
        auto_start: cfg.auto_start,
        log_retention_days: state
            .inner()
            .config
            .read()
            .map_err(|e| e.to_string())?
            .log_retention_days,
        expose_to_lan: state
            .inner()
            .config
            .read()
            .map_err(|e| e.to_string())?
            .expose_to_lan,
        share_over_tailscale: cfg.share_over_tailscale,
        share_url: share_url(&cfg),
        auto_update_interval_minutes: state
            .inner()
            .config
            .read()
            .map_err(|e| e.to_string())?
            .auto_update_interval_minutes,
        onboarding_completed,
    })
}

/// Persist that the user finished or skipped the onboarding flow.
#[tauri::command]
pub fn set_onboarding_completed(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    db::set_setting(&conn, "onboarding_completed", "1").map_err(|e| e.to_string())
}

#[tauri::command]
pub fn backup_database(state: State<'_, Arc<AppState>>, target_path: String) -> Result<(), String> {
    let target = std::path::PathBuf::from(target_path);
    if target.exists() {
        return Err("target file already exists".into());
    }
    std::fs::create_dir_all(target.parent().ok_or("invalid target path")?)
        .map_err(|e| e.to_string())?;

    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    let mut dst = rusqlite::Connection::open(&target).map_err(|e| e.to_string())?;
    let backup = rusqlite::backup::Backup::new(&conn, &mut dst).map_err(|e| e.to_string())?;
    backup
        .run_to_completion(5, std::time::Duration::from_millis(100), None)
        .map_err(|e| format!("backup failed: {e}"))?;
    Ok(())
}

#[tauri::command]
pub async fn restore_database(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    source_path: String,
) -> Result<(), String> {
    let source = std::path::PathBuf::from(source_path);
    if !source.exists() {
        return Err("source file does not exist".into());
    }
    // Validate that the source is a SQLite database.
    {
        let test = rusqlite::Connection::open(&source).map_err(|e| e.to_string())?;
        let ok: bool = test
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .map_err(|e| e.to_string())?;
        if !ok {
            return Err("source is not a valid SQLite database".into());
        }
    }

    // Never overwrite the live WAL database under open connections: record a
    // pending restore (applied on next boot by `apply_pending_restore`) and
    // shut down so the pool closes cleanly first.
    let marker = backend::restore_marker_path(&state.inner().db_path);
    let canonical = source.canonicalize().unwrap_or(source);
    std::fs::write(&marker, canonical.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    crate::graceful_exit(&app).await;
    Ok(())
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct AutoExportInput {
    pub days: u32,
    pub folder: String,
}

#[tauri::command]
pub fn set_auto_export(
    state: State<'_, Arc<AppState>>,
    input: AutoExportInput,
) -> Result<(), String> {
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "auto_export_days", &input.days.to_string())
            .map_err(|e| e.to_string())?;
        db::set_setting(&conn, "auto_export_folder", &input.folder).map_err(|e| e.to_string())?;
        drop(conn);
    }
    let mut cfg = state.inner().config.write().map_err(|e| e.to_string())?;
    cfg.auto_export_days = input.days;
    cfg.auto_export_folder = Some(input.folder);
    Ok(())
}

#[tauri::command]
pub fn maybe_run_auto_export(state: State<'_, Arc<AppState>>) -> Result<Option<String>, String> {
    if !backend::is_auto_export_due(&state)? {
        return Ok(None);
    }
    backend::run_auto_export_now(&state).map(Some)
}

#[tauri::command]
pub fn run_auto_export_now_cmd(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    backend::run_auto_export_now(&state)
}

#[tauri::command]
pub fn set_webhook_url(state: State<'_, Arc<AppState>>, url: Option<String>) -> Result<(), String> {
    let value = url.unwrap_or_default();
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "webhook_url", &value).map_err(|e| e.to_string())?;
        drop(conn);
    }
    state
        .inner()
        .config
        .write()
        .map_err(|e| e.to_string())?
        .webhook_url = Some(value).filter(|s| !s.is_empty());
    Ok(())
}

#[tauri::command]
pub async fn test_webhook(state: State<'_, Arc<AppState>>, url: String) -> Result<(), String> {
    crate::webhook::send_test(&state.inner().client, &url).await
}

#[tauri::command]
pub fn get_auto_start(app: AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn cleanup_logs_now(state: State<'_, Arc<AppState>>) -> Result<usize, String> {
    let days = state
        .inner()
        .config
        .read()
        .map_err(|e| e.to_string())?
        .log_retention_days;
    if days == 0 {
        return Ok(0);
    }
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    db::cleanup_old_logs(&conn, days).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_auto_start(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    enabled: bool,
) -> Result<bool, String> {
    if enabled {
        app.autolaunch().enable().map_err(|e| e.to_string())?;
    } else {
        app.autolaunch().disable().map_err(|e| e.to_string())?;
    }
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "auto_start", if enabled { "1" } else { "0" })
            .map_err(|e| e.to_string())?;
        drop(conn);
    }
    state
        .inner()
        .config
        .write()
        .map_err(|e| e.to_string())?
        .auto_start = enabled;
    Ok(enabled)
}

#[tauri::command]
pub fn set_log_retention_days(state: State<'_, Arc<AppState>>, days: u32) -> Result<u32, String> {
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "log_retention_days", &days.to_string())
            .map_err(|e| e.to_string())?;
        drop(conn);
    }
    state
        .inner()
        .config
        .write()
        .map_err(|e| e.to_string())?
        .log_retention_days = days;
    Ok(days)
}

#[tauri::command]
pub fn set_auto_update_interval_minutes(
    state: State<'_, Arc<AppState>>,
    minutes: u32,
) -> Result<u32, String> {
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "auto_update_interval_minutes", &minutes.to_string())
            .map_err(|e| e.to_string())?;
        drop(conn);
    }
    state
        .inner()
        .config
        .write()
        .map_err(|e| e.to_string())?
        .auto_update_interval_minutes = minutes;
    Ok(minutes)
}

#[tauri::command]
pub fn set_beta_channel(state: State<'_, Arc<AppState>>, enabled: bool) -> Result<bool, String> {
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "beta_channel", if enabled { "1" } else { "0" })
            .map_err(|e| e.to_string())?;
        drop(conn);
    }
    state
        .inner()
        .config
        .write()
        .map_err(|e| e.to_string())?
        .beta_channel = enabled;
    Ok(enabled)
}

#[tauri::command]
pub fn set_expose_to_lan(state: State<'_, Arc<AppState>>, enabled: bool) -> Result<(), String> {
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "expose_to_lan", if enabled { "1" } else { "0" })
            .map_err(|e| e.to_string())?;
        drop(conn);
    }
    state
        .inner()
        .config
        .write()
        .map_err(|e| e.to_string())?
        .expose_to_lan = enabled;
    Ok(())
}

#[tauri::command]
pub fn set_share_over_tailscale(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<String, String> {
    let state = state.inner();
    if enabled {
        crate::share::enable(state).map_err(|e| e.to_string())
    } else {
        crate::share::disable(state).map_err(|e| e.to_string())?;
        Ok(String::new())
    }
}

#[tauri::command]
pub fn set_budget(state: State<'_, Arc<AppState>>, budget: f64) -> Result<(), String> {
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::set_setting(&conn, "budget", &budget.to_string()).map_err(|e| e.to_string())?;
        drop(conn);
    }
    state
        .inner()
        .config
        .write()
        .map_err(|e| e.to_string())?
        .budget = budget;
    state.inner().refresh_tray();
    Ok(())
}

#[tauri::command]
pub fn set_port(state: State<'_, Arc<AppState>>, port: u16) -> Result<(), String> {
    // Persist; applied on next app launch (listener is bound at startup).
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    db::set_setting(&conn, "port", &port.to_string()).map_err(|e| e.to_string())?;
    state
        .inner()
        .config
        .write()
        .map_err(|e| e.to_string())?
        .port = port;
    Ok(())
}

#[tauri::command]
pub fn pause_resume(state: State<'_, Arc<AppState>>) -> Result<bool, String> {
    Ok(state.inner().toggle_pause())
}

#[tauri::command]
pub fn get_today_spend(state: State<'_, Arc<AppState>>) -> Result<SpendDto, String> {
    Ok(SpendDto {
        today: state.inner().today_spend(),
        budget: state
            .inner()
            .config
            .read()
            .map_err(|e| e.to_string())?
            .budget,
    })
}

#[tauri::command]
pub fn get_logs(
    state: State<'_, Arc<AppState>>,
    limit: Option<u64>,
    days: Option<u64>,
) -> Result<Vec<LogRow>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    db::list_logs(&conn, limit.unwrap_or(5000), days).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct LogFilterInput {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub project: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LogListResult {
    pub rows: Vec<LogRow>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[tauri::command]
pub fn get_logs_filtered(
    state: State<'_, Arc<AppState>>,
    filter: LogFilterInput,
) -> Result<LogListResult, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    let f = db::LogFilter {
        provider: filter.provider,
        model: filter.model,
        project: filter.project,
        start: filter.start,
        end: filter.end,
        page: filter.page.unwrap_or(1),
        page_size: filter.page_size.unwrap_or(50).max(1),
    };
    let rows = db::list_logs_filtered(&conn, &f).map_err(|e| e.to_string())?;
    let total = db::count_logs_filtered(&conn, &f).map_err(|e| e.to_string())?;
    Ok(LogListResult {
        rows,
        total,
        page: f.page,
        page_size: f.page_size,
    })
}

#[tauri::command]
pub fn write_text_file(app: AppHandle, path: String, content: String) -> Result<(), String> {
    // The frontend only passes save-dialog paths; refuse anything outside the
    // user's home directory so the webview cannot overwrite arbitrary files.
    // Also reject any symlink in the path so an in-home path cannot be
    // redirected to a sensitive system file.
    let target = std::path::PathBuf::from(&path);
    let parent = target.parent().ok_or("invalid target path")?;
    if !parent.exists() {
        return Err("target directory does not exist".into());
    }
    reject_symlink_components(&target)?;

    let home = app
        .path()
        .home_dir()
        .map_err(|e| e.to_string())?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let canonical_parent = parent.canonicalize().map_err(|e| e.to_string())?;
    if !canonical_parent.starts_with(&home) {
        return Err("refusing to write outside the home directory".into());
    }
    std::fs::write(&target, content).map_err(|e| e.to_string())
}

/// Walk the supplied path without following symlinks. Reject it if any
/// existing component is a symlink, which could re-point an in-home path to
/// a file outside the home directory.
fn reject_symlink_components(path: &std::path::Path) -> Result<(), String> {
    let mut buf = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(p) => {
                buf = std::path::PathBuf::from(p.as_os_str());
                continue;
            }
            std::path::Component::RootDir => {
                buf = std::path::PathBuf::from(std::path::MAIN_SEPARATOR_STR);
                continue;
            }
            std::path::Component::CurDir => continue,
            std::path::Component::ParentDir => {
                buf.pop();
                continue;
            }
            std::path::Component::Normal(name) => buf.push(name),
        }
        if buf.exists() {
            let meta = std::fs::symlink_metadata(&buf).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                return Err(format!("path contains symlink: {}", buf.display()));
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub fn get_models(state: State<'_, Arc<AppState>>) -> Result<Vec<ModelInfo>, String> {
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    let mut out: Vec<ModelInfo> = Vec::new();
    for p in &cfg.providers {
        for m in &p.models {
            out.push(ModelInfo {
                id: m.local.clone(),
                provider: p.name.clone(),
            });
        }
    }
    Ok(out)
}

/// Export logs as CSV or JSON text (frontend triggers a Blob download).
#[tauri::command]
pub fn export_logs(
    state: State<'_, Arc<AppState>>,
    format: String,
    days: Option<u64>,
) -> Result<String, String> {
    let rows = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::list_logs(&conn, 100_000, days).map_err(|e| e.to_string())?
    };
    match format.as_str() {
        "json" => Ok(serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?),
        _ => {
            // CSV
            let mut w = String::from(
                "timestamp,provider,model,prompt_tokens,completion_tokens,cost,project\n",
            );
            for r in rows.iter().rev() {
                w.push_str(&format!(
                    "{},{},{},{},{},{:.6},{}\n",
                    r.ts,
                    backend::csv_escape(&r.provider),
                    backend::csv_escape(&r.model),
                    r.prompt_tokens,
                    r.completion_tokens,
                    r.cost,
                    r.project_tag.as_deref().unwrap_or(""),
                ));
            }
            Ok(w)
        }
    }
}

/// Export audit events as CSV or JSON text.
#[tauri::command]
pub fn export_audit_logs(
    state: State<'_, Arc<AppState>>,
    format: String,
    days: u32,
) -> Result<String, String> {
    let rows = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::list_audit_events(&conn, days, 100_000).map_err(|e| e.to_string())?
    };
    match format.as_str() {
        "json" => Ok(serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?),
        _ => {
            let mut w = String::from("timestamp,event_type,details\n");
            for r in rows.iter().rev() {
                w.push_str(&format!(
                    "{},{},{}\n",
                    r.ts,
                    backend::csv_escape(&r.event_type),
                    backend::csv_escape(&r.details),
                ));
            }
            Ok(w)
        }
    }
}

/// Fetch the provider's /v1/models, persist the discovered model list, reload
/// config. Returns the new model list.
#[tauri::command]
pub async fn refresh_models(
    state: State<'_, Arc<AppState>>,
    id: i64,
) -> Result<Vec<crate::config::ModelMapping>, String> {
    let provider = {
        let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
        cfg.providers
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .ok_or("provider not found")?
    };
    let api_key = crate::secrets::get(&provider.name)?;
    let base = provider.base_url.trim_end_matches('/');
    let url = match provider.format {
        crate::config::ProviderFormat::Google => format!("{base}/v1beta/models"),
        _ => format!("{base}/v1/models"),
    };
    let mut req = state.inner().client.get(&url);
    req = match provider.auth {
        crate::config::AuthScheme::Bearer => req.bearer_auth(&api_key),
        crate::config::AuthScheme::XApiKey => req
            .header("x-api-key", &api_key)
            .header("anthropic-version", "2023-06-01"),
        crate::config::AuthScheme::ApiKey => req.header("api-key", &api_key),
        crate::config::AuthScheme::XGoogApiKey => req.header("x-goog-api-key", &api_key),
    };
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "provider returned {status}: {}",
            body.chars().take(200).collect::<String>()
        ));
    }
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;

    // Google returns { "models": [{ "name": "models/gemini-..." }] };
    // OpenAI/Anthropic return { "data": [{ "id": "..." }] }.
    let mut names: Vec<String> = match provider.format {
        crate::config::ProviderFormat::Google => v
            .get("models")
            .and_then(|d| d.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        m.get("name")
                            .and_then(|x| x.as_str())
                            .map(|s| s.strip_prefix("models/").unwrap_or(s).to_string())
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => v
            .get("data")
            .and_then(|d| d.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(|x| x.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
    };
    names.sort();
    let models: Vec<crate::config::ModelMapping> = names
        .into_iter()
        .map(|name| crate::config::ModelMapping {
            local: name.clone(),
            remote: name,
            pricing: crate::cost::PricingProfile::default(),
        })
        .collect();
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::update_provider_models(&conn, id, &models).map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    Ok(models)
}

// ---- projects ----

#[tauri::command]
pub fn list_projects(state: State<'_, Arc<AppState>>) -> Result<Vec<Project>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    db::list_projects(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_project(
    state: State<'_, Arc<AppState>>,
    input: ProjectInput,
) -> Result<Project, String> {
    if input.name.trim().is_empty() || input.label_key.trim().is_empty() {
        return Err("name and label_key are required".into());
    }
    let id = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::insert_project(&conn, &input).map_err(|e| e.to_string())?
    };
    // reload config
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.audit("project_added", &format!("name={}", input.name));
    Ok(Project {
        id,
        name: input.name,
        label_key: input.label_key,
        budget: input.budget,
        budget_period: input.budget_period,
        budget_action: input.budget_action,
    })
}

#[tauri::command]
pub fn delete_project(state: State<'_, Arc<AppState>>, id: i64) -> Result<(), String> {
    let name = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let projects = db::list_projects(&conn).map_err(|e| e.to_string())?;
        let name = projects.iter().find(|p| p.id == id).map(|p| p.name.clone());
        drop(conn);
        name
    };
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::delete_project(&conn, id).map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    if let Some(name) = name {
        state.audit("project_deleted", &format!("name={name}"));
    }
    Ok(())
}

// ---- limits ----

/// A `Model`-scope limit is enforced by substring-matching the requested model
/// against `model_pattern`; with no pattern there is nothing to match, so the
/// limit would silently enforce nothing. Reject it at the boundary rather than
/// storing a row that looks active in the UI but never fires.
fn validate_model_pattern(scope: LimitScope, model_pattern: Option<&str>) -> Result<(), String> {
    if scope == LimitScope::Model && model_pattern.map(|p| p.trim().is_empty()).unwrap_or(true) {
        return Err("a model-scoped limit requires a model pattern".into());
    }
    Ok(())
}

#[tauri::command]
pub fn list_limits(state: State<'_, Arc<AppState>>) -> Result<Vec<Limit>, String> {
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    Ok(cfg.limits.clone())
}

#[tauri::command]
pub fn add_limit(state: State<'_, Arc<AppState>>, input: LimitInput) -> Result<Limit, String> {
    validate_model_pattern(input.scope, input.model_pattern.as_deref())?;
    let id = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::insert_limit(&conn, &input).map_err(|e| e.to_string())?
    };
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.inner().refresh_tray();
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    cfg.limits
        .iter()
        .find(|l| l.id == id)
        .cloned()
        .ok_or("limit not found after insert".into())
}

#[tauri::command]
pub fn update_limit(
    state: State<'_, Arc<AppState>>,
    id: i64,
    input: LimitInput,
) -> Result<Limit, String> {
    validate_model_pattern(input.scope, input.model_pattern.as_deref())?;
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::update_limit(&conn, id, &input).map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.inner().refresh_tray();
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    cfg.limits
        .iter()
        .find(|l| l.id == id)
        .cloned()
        .ok_or("limit not found after update".into())
}

#[tauri::command]
pub fn delete_limit(state: State<'_, Arc<AppState>>, id: i64) -> Result<(), String> {
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::delete_limit(&conn, id).map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.inner().refresh_tray();
    Ok(())
}

#[tauri::command]
pub fn list_limit_groups(state: State<'_, Arc<AppState>>) -> Result<Vec<LimitGroup>, String> {
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    Ok(cfg.limit_groups.clone())
}

#[tauri::command]
pub fn add_limit_group(
    state: State<'_, Arc<AppState>>,
    input: LimitGroupInput,
) -> Result<LimitGroup, String> {
    validate_model_pattern(input.scope, input.model_pattern.as_deref())?;
    let id = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::insert_limit_group(&conn, &input).map_err(|e| e.to_string())?
    };
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.inner().refresh_tray();
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    cfg.limit_groups
        .iter()
        .find(|g| g.id == id)
        .cloned()
        .ok_or("limit group not found after insert".into())
}

#[tauri::command]
pub fn update_limit_group(
    state: State<'_, Arc<AppState>>,
    id: i64,
    input: LimitGroupInput,
) -> Result<LimitGroup, String> {
    validate_model_pattern(input.scope, input.model_pattern.as_deref())?;
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::update_limit_group(&conn, id, &input).map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.inner().refresh_tray();
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    cfg.limit_groups
        .iter()
        .find(|g| g.id == id)
        .cloned()
        .ok_or("limit group not found after update".into())
}

#[tauri::command]
pub fn delete_limit_group(state: State<'_, Arc<AppState>>, id: i64) -> Result<(), String> {
    {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::delete_limit_group(&conn, id).map_err(|e| e.to_string())?;
        let new_cfg = db::load_config(&conn).map_err(|e| e.to_string())?;
        drop(conn);
        *state.inner().config.write().map_err(|e| e.to_string())? = new_cfg;
    }
    state.inner().refresh_tray();
    Ok(())
}

#[tauri::command]
pub fn get_limit_group_status(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<LimitGroupStatusDto>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for group in &cfg.limit_groups {
        if !group.enabled {
            continue;
        }
        let used = db::usage_for_limit_group(&conn, group).unwrap_or(0.0);
        let ratio = if group.cap > 0.0 {
            used / group.cap
        } else {
            0.0
        };
        out.push(LimitGroupStatusDto {
            group: group.clone(),
            used,
            ratio,
        });
    }
    Ok(out)
}

#[tauri::command]
pub fn get_limit_status(state: State<'_, Arc<AppState>>) -> Result<Vec<LimitStatusDto>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for limit in &cfg.limits {
        if !limit.enabled {
            continue;
        }
        let used = db::usage_for_limit(&conn, limit).unwrap_or(0.0);
        let ratio = if limit.cap > 0.0 {
            used / limit.cap
        } else {
            0.0
        };
        out.push(LimitStatusDto {
            limit: limit.clone(),
            used,
            ratio,
        });
    }
    Ok(out)
}

#[tauri::command]
pub fn get_limit_presets() -> Vec<LimitPreset> {
    vec![
        LimitPreset {
            name: "$50 / day".into(),
            input: LimitInput {
                name: "Daily money cap".into(),
                metric: LimitMetric::Money,
                period: LimitPeriod::Daily,
                cap: 50.0,
                warning_threshold: 0.8,
                scope: LimitScope::Global,
                scope_id: None,
                action: LimitAction::Warn,
                enabled: true,
                active_hours_start: None,
                active_hours_end: None,
                active_days: 0b1111111,
                model_pattern: None,
            },
        },
        LimitPreset {
            name: "1 M tokens / month".into(),
            input: LimitInput {
                name: "Monthly token cap".into(),
                metric: LimitMetric::Tokens,
                period: LimitPeriod::Monthly,
                cap: 1_000_000.0,
                warning_threshold: 0.8,
                scope: LimitScope::Global,
                scope_id: None,
                action: LimitAction::Warn,
                enabled: true,
                active_hours_start: None,
                active_hours_end: None,
                active_days: 0b1111111,
                model_pattern: None,
            },
        },
        LimitPreset {
            name: "1 000 requests / day".into(),
            input: LimitInput {
                name: "Daily request cap".into(),
                metric: LimitMetric::Requests,
                period: LimitPeriod::Daily,
                cap: 1000.0,
                warning_threshold: 0.9,
                scope: LimitScope::Global,
                scope_id: None,
                action: LimitAction::Block,
                enabled: true,
                active_hours_start: None,
                active_hours_end: None,
                active_days: 0b1111111,
                model_pattern: None,
            },
        },
        LimitPreset {
            name: "5 hours / day".into(),
            input: LimitInput {
                name: "Daily time cap".into(),
                metric: LimitMetric::TimeSec,
                period: LimitPeriod::Daily,
                cap: 5.0 * 3600.0,
                warning_threshold: 0.8,
                scope: LimitScope::Global,
                scope_id: None,
                action: LimitAction::Warn,
                enabled: true,
                active_hours_start: None,
                active_hours_end: None,
                active_days: 0b1111111,
                model_pattern: None,
            },
        },
        LimitPreset {
            name: "5 hours / week".into(),
            input: LimitInput {
                name: "Weekly time cap".into(),
                metric: LimitMetric::TimeSec,
                period: LimitPeriod::Weekly,
                cap: 5.0 * 3600.0,
                warning_threshold: 0.8,
                scope: LimitScope::Global,
                scope_id: None,
                action: LimitAction::Warn,
                enabled: true,
                active_hours_start: None,
                active_hours_end: None,
                active_days: 0b1111111,
                model_pattern: None,
            },
        },
    ]
}

// ---- provider health ----

#[tauri::command]
pub async fn check_provider_health(
    state: State<'_, Arc<AppState>>,
    id: i64,
) -> Result<ProviderHealth, String> {
    let provider = {
        let cfg = state.inner().config.read().map_err(|e| e.to_string())?;
        cfg.providers
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .ok_or("provider not found")?
    };
    let health = health::check_provider(&state.inner().client, &provider).await;
    state
        .inner()
        .provider_health_cache()
        .lock()
        .map(|mut c| c.insert(id, health.clone()))
        .map_err(|e| e.to_string())?;
    Ok(health)
}

#[tauri::command]
pub fn get_provider_healths(
    state: State<'_, Arc<AppState>>,
) -> Result<std::collections::HashMap<i64, ProviderHealth>, String> {
    Ok(state.inner().all_provider_health())
}

// License commands live in crate::license; update commands in crate::updater.

#[tauri::command]
pub fn get_provider_usage(
    state: State<'_, Arc<AppState>>,
    provider_id: i64,
    days: u64,
) -> Result<Vec<db::DailyUsage>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    let name: String = conn
        .query_row(
            "SELECT name FROM providers WHERE id = ?1",
            params![provider_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    db::provider_daily_usage(&conn, &name, days).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_project_usage(
    state: State<'_, Arc<AppState>>,
    project_tag: String,
    days: u64,
) -> Result<Vec<db::DailyUsage>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    let tag = if project_tag.is_empty() {
        None
    } else {
        Some(project_tag.as_str())
    };
    db::project_daily_usage(&conn, tag, days).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_project_totals(
    state: State<'_, Arc<AppState>>,
    days: u64,
) -> Result<Vec<db::ProjectTotal>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    db::project_totals(&conn, days).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_monthly_usage(
    state: State<'_, Arc<AppState>>,
    months: Option<u32>,
) -> Result<Vec<db::MonthlyUsage>, String> {
    let conn = state.inner().db.get().map_err(|e| e.to_string())?;
    db::monthly_usage(&conn, months.unwrap_or(12)).map_err(|e| e.to_string())
}

// ---- Routing engine (external LiteLLM) ----

fn engine_data_dir(state: &AppState) -> Result<std::path::PathBuf, String> {
    state
        .db_path
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| "database path has no parent directory".to_string())
}

/// Status of the external routing engine (LiteLLM).
#[tauri::command]
pub async fn engine_status(
    state: State<'_, Arc<AppState>>,
) -> Result<crate::engine::EngineStatus, String> {
    Ok(crate::engine::status(&state.inner().client).await)
}

/// Generate the engine config from current providers and start the engine.
#[tauri::command]
pub async fn engine_start(
    state: State<'_, Arc<AppState>>,
) -> Result<crate::engine::EngineStatus, String> {
    let providers = {
        let conn = state.inner().db.get().map_err(|e| e.to_string())?;
        db::list_providers(&conn).map_err(|e| e.to_string())?
    };
    let data_dir = engine_data_dir(state.inner())?;
    crate::engine::start(&providers, &data_dir, &state.inner().client).await
}

/// Stop the external routing engine. Idempotent.
#[tauri::command]
pub async fn engine_stop(
    state: State<'_, Arc<AppState>>,
) -> Result<crate::engine::EngineStatus, String> {
    Ok(crate::engine::stop(&state.inner().client).await)
}

#[cfg(test)]
mod tests {
    use crate::backend::{apply_pending_restore, restore_marker_path};

    fn make_sqlite_db(path: &std::path::Path, value: i64) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE t (x INTEGER); INSERT INTO t VALUES ({value});"
        ))
        .unwrap();
    }

    fn read_value(path: &std::path::Path) -> i64 {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn pending_restore_swaps_db_and_removes_marker() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tokenguard.db");
        let backup_path = dir.path().join("backup.db");
        make_sqlite_db(&db_path, 1);
        make_sqlite_db(&backup_path, 2);

        // Stale WAL/SHM files from the old database must be dropped.
        let wal = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let shm = std::path::PathBuf::from(format!("{}-shm", db_path.display()));
        std::fs::write(&wal, b"stale").unwrap();
        std::fs::write(&shm, b"stale").unwrap();

        let marker = restore_marker_path(&db_path);
        std::fs::write(&marker, backup_path.to_string_lossy().as_bytes()).unwrap();

        apply_pending_restore(&db_path);

        assert!(!marker.exists());
        assert!(!wal.exists());
        assert!(!shm.exists());
        assert_eq!(read_value(&db_path), 2);
    }

    #[test]
    fn pending_restore_missing_source_removes_marker_and_keeps_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tokenguard.db");
        make_sqlite_db(&db_path, 1);

        let marker = restore_marker_path(&db_path);
        std::fs::write(
            &marker,
            dir.path().join("gone.db").to_string_lossy().as_bytes(),
        )
        .unwrap();

        apply_pending_restore(&db_path);

        assert!(!marker.exists());
        assert_eq!(read_value(&db_path), 1);
    }

    #[test]
    fn pending_restore_non_sqlite_source_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tokenguard.db");
        make_sqlite_db(&db_path, 1);
        let bogus = dir.path().join("not-a-db.txt");
        std::fs::write(&bogus, b"plain text").unwrap();

        let marker = restore_marker_path(&db_path);
        std::fs::write(&marker, bogus.to_string_lossy().as_bytes()).unwrap();

        apply_pending_restore(&db_path);

        assert!(!marker.exists());
        assert_eq!(read_value(&db_path), 1);
    }

    #[test]
    fn no_marker_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tokenguard.db");
        make_sqlite_db(&db_path, 1);
        apply_pending_restore(&db_path);
        assert_eq!(read_value(&db_path), 1);
    }
}
