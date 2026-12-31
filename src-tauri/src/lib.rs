//! The desktop app around `crate-core`: one window, and the commands it may call.

mod commands;
mod shell;
mod signin;

use std::sync::Arc;
use std::time::Instant;

use crate_core::engine::Engine;
use crate_core::logs::LogBuffer;
use crate_core::paths::AppPaths;
use tauri::{App, Manager, RunEvent, WindowEvent};

/// Everything up to the point where the window is about to open.
pub fn build() -> tauri::Result<App> {
    let started = Instant::now();
    let logs = LogBuffer::default();
    logs.install();

    let mut builder = tauri::Builder::default();
    // A second start only brings the first one to the front. A copy with its own data
    // folder, for trying things out, is a different app. This plugin has to come first.
    if !AppPaths::is_isolated() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| shell::show(app)));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(signin::SignIns::default())
        .invoke_handler(tauri::generate_handler![
            commands::subscribe,
            commands::detect,
            commands::add_links,
            commands::search,
            commands::search_own,
            commands::shelf,
            commands::cancel_job,
            commands::retry_job,
            commands::download_again,
            commands::look_for_new,
            commands::reveal_playlist,
            commands::history_size,
            commands::forget_history,
            commands::clear_finished,
            commands::watch_job,
            commands::unwatch_job,
            commands::reveal_job,
            commands::open_job_source,
            commands::start_scan,
            commands::cancel_scan,
            commands::remove_scan,
            commands::queue_scan,
            commands::open_scan_track,
            commands::copy_playlist,
            commands::confirm_copy,
            commands::retry_copy,
            commands::cancel_copy,
            commands::remove_copy,
            commands::watch_copy,
            commands::unwatch_copy,
            commands::sync_pair,
            commands::forecast,
            commands::sync_everything,
            commands::sync_all,
            commands::sync_route,
            commands::follow_route,
            commands::remove_route,
            commands::cancel_round,
            commands::close_round,
            commands::update_pair,
            commands::remove_pair,
            commands::update_settings,
            commands::pick_folder,
            commands::open_folder,
            commands::accounts,
            commands::site_login,
            commands::add_cookies,
            commands::remove_cookies,
            commands::set_spotify,
            commands::remove_spotify,
            commands::spotify_login,
            commands::tidal_login,
            commands::tidal_paste,
            commands::login_reopen,
            commands::login_cancel,
            commands::logout,
            commands::tools,
            commands::install_tool,
            commands::watch_logs,
            commands::clear_logs,
            commands::open_link,
            commands::open_help,
        ])
        .on_menu_event(|app, event| shell::on_menu(app, event.id().as_ref()))
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event
                && window.label() == shell::WINDOW
            {
                api.prevent_close();
                shell::close_window(window.app_handle());
            }
        })
        .on_page_load(move |webview, page| {
            if page.event() == tauri::webview::PageLoadEvent::Finished && webview.label() == shell::WINDOW {
                tracing::info!("window ready after {} ms", started.elapsed().as_millis());
            }
        })
        .setup(move |app| {
            let handle = app.handle();
            // The engine starts background tasks, so it needs to run inside the runtime.
            let engine = tauri::async_runtime::block_on(async { Engine::start(AppPaths::discover()?, logs) });
            match engine {
                Ok(engine) => app.manage(engine),
                Err(err) => {
                    shell::give_up(handle, &err.to_string());
                    return Ok(());
                }
            };
            shell::quit_on_signals(handle);
            #[cfg(target_os = "macos")]
            app.set_menu(shell::build_menu(handle)?)?;
            shell::open_window(handle)?;
            // Nice to have; some Linux desktops have no place for it.
            if let Err(err) = shell::build_tray(handle) {
                tracing::warn!("no tray icon: {err}");
            }
            Ok(())
        })
        .build(tauri::generate_context!())
}

/// Runs until the user quits.
pub fn run(app: App) {
    app.run(|app, event| match event {
        // Also reached when the computer shuts down or the Dock is used to quit.
        RunEvent::Exit => {
            if let Some(engine) = app.try_state::<Arc<Engine>>() {
                engine.shutdown();
            }
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => shell::show(app),
        _ => {}
    });
}
