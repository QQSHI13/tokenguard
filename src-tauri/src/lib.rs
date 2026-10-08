//! Token Guard — local LLM gateway.

pub mod backend;
pub mod cli;
#[cfg(feature = "gui")]
mod commands;
mod config;
mod cost;
mod db;
pub mod engine;
mod health;
#[cfg(feature = "gui")]
mod license;
mod limits;
#[cfg(feature = "gui")]
mod notifications;
pub mod notifier;
mod proxy;
mod secrets;
mod share;
mod state;
#[cfg(feature = "gui")]
mod updater;
mod version;
mod webhook;

#[cfg(feature = "gui")]
use std::sync::Arc;
#[cfg(feature = "gui")]
use tauri::{AppHandle, Manager, Runtime};

/// Close every webview window, wait briefly for WebView2 teardown, then exit.
///
/// Calling `app.exit(0)` immediately can leave WebView2 mid-shutdown and print
/// `Failed to unregister class Chrome_WidgetWin_0. Error = 1412` on Windows.
/// Closing windows first and sleeping a little lets the renderer clean up.
#[cfg(feature = "gui")]
pub async fn graceful_exit<R: Runtime>(app: &AppHandle<R>) {
    if let Some(state) = app.try_state::<Arc<crate::state::AppState>>() {
        state.shutdown();
    }
    for (_label, window) in app.webview_windows() {
        let _ = window.close();
    }
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    app.exit(0);
}

#[cfg(feature = "gui")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt::try_init();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .invoke_handler(tauri::generate_handler![
            commands::list_providers,
            commands::add_provider,
            commands::update_provider,
            commands::delete_provider,
            commands::set_provider_key,
            commands::get_settings,
            commands::set_budget,
            commands::set_port,
            commands::set_expose_to_lan,
            commands::set_log_retention_days,
            commands::cleanup_logs_now,
            commands::set_webhook_url,
            commands::test_webhook,
            commands::pause_resume,
            commands::get_today_spend,
            commands::get_logs,
            commands::write_text_file,
            commands::get_models,
            commands::export_logs,
            commands::export_audit_logs,
            commands::refresh_models,
            commands::list_projects,
            commands::add_project,
            commands::delete_project,
            commands::keyring_selftest,
            commands::list_limits,
            commands::add_limit,
            commands::update_limit,
            commands::delete_limit,
            commands::get_limit_status,
            commands::get_limit_presets,
            commands::list_limit_groups,
            commands::add_limit_group,
            commands::update_limit_group,
            commands::delete_limit_group,
            commands::get_limit_group_status,
            license::get_license_key,
            license::set_license_key,
            license::delete_license_key,
            license::get_registered_devices,
            license::get_device_fingerprint,
            updater::check_for_update,
            updater::download_update,
            updater::install_update,
            commands::get_provider_usage,
            commands::get_project_usage,
            commands::get_project_totals,
            commands::get_monthly_usage,
            commands::check_provider_health,
            commands::get_provider_healths,
            commands::get_logs_filtered,
            commands::backup_database,
            commands::restore_database,
            commands::set_auto_export,
            commands::maybe_run_auto_export,
            commands::run_auto_export_now_cmd,
            commands::get_auto_start,
            commands::set_auto_start,
            commands::set_auto_update_interval_minutes,
            commands::set_beta_channel,
            commands::set_share_over_tailscale,
            commands::set_onboarding_completed,
            commands::engine_status,
            commands::engine_start,
            commands::engine_stop,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            let notifier = Some(Box::new(crate::notifications::TauriNotifier::new(handle))
                as Box<dyn crate::notifier::Notifier + Send + Sync>);
            let dir = app.path().app_data_dir()?;
            let backend::BackendInit {
                state,
                port,
                expose_to_lan,
                share_over_tailscale,
            } = backend::init_backend(dir, notifier)?;

            // Native tray (left-click toggles pause; menu items below).
            state::build_tray(app.handle())?;

            app.manage(state.clone());

            // Spawn the proxy in the Tauri tokio runtime.
            let s = state.clone();
            let shutdown_rx = state.shutdown_rx();
            tauri::async_runtime::spawn(async move {
                if let Err(e) =
                    proxy::server::serve(s, port, expose_to_lan, share_over_tailscale, shutdown_rx)
                        .await
                {
                    tracing::error!("proxy server error: {e}");
                }
            });

            state.refresh_tray();
            tracing::info!("Token Guard started — proxy on http://127.0.0.1:{port}");

            // Graceful Ctrl+C: close windows first so WebView2 can tear down
            // before the process exits (avoids the "Failed to unregister class" noise).
            let ah = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    tracing::info!("Ctrl+C received, exiting gracefully");
                    graceful_exit(&ah).await;
                }
            });

            Ok(())
        })
        .on_menu_event(state::handle_menu_event)
        .on_window_event(|window, event| {
            // Close → hide to tray (keeps the proxy running).
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Token Guard");
}
