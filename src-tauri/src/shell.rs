//! The window, the menu, the tray icon, and closing down properly.

use std::sync::Arc;

use crate_core::engine::Engine;
use crate_core::paths::AppPaths;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::Color;
use tauri::{AppHandle, Manager, Theme, Url, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::commands::show_in_files;

pub const WINDOW: &str = "main";

/// The window only ever shows the app itself. Links open in the browser instead.
fn is_own_page(url: &Url) -> bool {
    match url.scheme() {
        "tauri" => url.host_str() == Some("localhost"),
        // How Windows and Android spell the same thing.
        "http" | "https" => url.host_str() == Some("tauri.localhost"),
        _ => false,
    }
}

pub fn open_window(app: &AppHandle) -> tauri::Result<()> {
    let mut window = WebviewWindowBuilder::new(app, WINDOW, WebviewUrl::App("index.html".into()));
    if AppPaths::is_isolated() {
        // Leave no traces of the web view outside that folder either.
        window = if cfg!(target_os = "macos") {
            window.incognito(true)
        } else {
            window.data_directory(app.state::<Arc<Engine>>().core.paths.cache.join("webview"))
        };
    }
    let window = window
        .title("Crate")
        .inner_size(1400.0, 900.0)
        .min_inner_size(760.0, 560.0)
        .center()
        // Matches the page, so there is no flash of white while it loads.
        .background_color(Color(8, 10, 13, 255))
        // The page has its own way of zooming; see `ui/js/zoom.js`.
        .zoom_hotkeys_enabled(false)
        .on_navigation(is_own_page)
        .build()?;
    let zoom = app.state::<Arc<Engine>>().core.settings.get().zoom;
    if (zoom - 1.0).abs() > f64::EPSILON {
        window.set_zoom(zoom)?;
    }
    if window.theme().is_ok_and(|theme| theme == Theme::Light) {
        let _ = window.set_background_color(Some(Color(244, 245, 242, 255)));
    }
    Ok(())
}

/// Nothing works without the engine: say why, and stop.
pub fn give_up(app: &AppHandle, reason: &str) {
    let handle = app.clone();
    app.dialog()
        .message(reason)
        .title("Crate cannot start")
        .kind(MessageDialogKind::Error)
        .show(move |_| handle.exit(1));
}

/// Clean up as well when the app is told to stop from the outside, such as at log out.
pub fn quit_on_signals(app: &AppHandle) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        for kind in [SignalKind::terminate(), SignalKind::interrupt(), SignalKind::hangup()] {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                if let Ok(mut signals) = signal(kind) {
                    signals.recv().await;
                    app.exit(0);
                }
            });
        }
    }
    #[cfg(not(unix))]
    let _ = app;
}

pub fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Closing the window keeps the app, and with it the downloads, running. Where that is
/// not customary (anywhere but on a Mac) this only happens when there is work to finish.
pub fn close_window(app: &AppHandle) {
    let busy = app.state::<Arc<Engine>>().is_busy();
    let can_return = cfg!(target_os = "macos") || (busy && app.tray_by_id("tray").is_some());
    if !can_return {
        return quit(app);
    }
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.hide();
    }
}

/// Quit, but ask first if that would cut off downloads.
pub fn quit(app: &AppHandle) {
    if !app.state::<Arc<Engine>>().is_busy() {
        return leave(app);
    }
    show(app);
    let handle = app.clone();
    app.dialog()
        .message("Downloads are still running. If you quit now, unfinished tracks are discarded.")
        .title("Quit Crate?")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom("Quit".into(), "Keep downloading".into()))
        .show(move |confirmed| {
            if confirmed {
                leave(&handle);
            }
        });
}

fn leave(app: &AppHandle) {
    app.state::<Arc<Engine>>().shutdown();
    app.exit(0);
}

pub fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "show", "Show Crate", true, None::<&str>)?;
    let folder = MenuItem::with_id(app, "folder", "Open download folder", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Crate", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &folder, &quit_item])?;
    let mut tray = TrayIconBuilder::with_id("tray").tooltip("Crate").menu(&menu);
    if cfg!(target_os = "macos") {
        // A silhouette that macOS colours to match the menu bar.
        let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
        tray = tray.icon_templated(icon);
    } else {
        if let Some(icon) = app.default_window_icon() {
            tray = tray.icon(icon.clone());
        }
        tray = tray.show_menu_on_left_click(false).on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show(tray.app_handle());
            }
        });
    }
    tray.build(app)?;
    Ok(())
}

pub fn on_menu(app: &AppHandle, id: &str) {
    match id {
        "show" => show(app),
        "quit" => quit(app),
        "folder" => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let engine = app.state::<Arc<Engine>>();
                let opened = async { show_in_files(engine.download_dir().await?).await };
                if let Err(err) = opened.await {
                    tracing::warn!("{err}");
                    show(&app);
                }
            });
        }
        _ => {}
    }
}

/// The menu bar on a Mac. Without an Edit menu, copy and paste would not work, and the
/// standard Quit item would end the app without asking.
#[cfg(target_os = "macos")]
pub fn build_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    use tauri::menu::{AboutMetadataBuilder, PredefinedMenuItem as Item, Submenu};
    let about = AboutMetadataBuilder::new()
        .version(Some(env!("CARGO_PKG_VERSION")))
        .license(Some("MIT License"))
        .website(Some("https://github.com/mitchhvl/crate-desktop"))
        .build();
    let quit = MenuItem::with_id(app, "quit", "Quit Crate", true, Some("Cmd+Q"))?;
    let main = Submenu::with_items(
        app,
        "Crate",
        true,
        &[
            &Item::about(app, None, Some(about))?,
            &Item::separator(app)?,
            &Item::hide(app, None)?,
            &Item::hide_others(app, None)?,
            &Item::show_all(app, None)?,
            &Item::separator(app)?,
            &quit,
        ],
    )?;
    let edit = Submenu::with_items(
        app,
        "Edit",
        true,
        &[
            &Item::undo(app, None)?,
            &Item::redo(app, None)?,
            &Item::separator(app)?,
            &Item::cut(app, None)?,
            &Item::copy(app, None)?,
            &Item::paste(app, None)?,
            &Item::select_all(app, None)?,
        ],
    )?;
    let window = Submenu::with_items(
        app,
        "Window",
        true,
        &[&Item::minimize(app, None)?, &Item::fullscreen(app, None)?, &Item::close_window(app, None)?],
    )?;
    Menu::with_items(app, &[&main, &edit, &window])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_stays_on_its_own_page() {
        let own = |u: &str| is_own_page(&Url::parse(u).unwrap());
        assert!(own("tauri://localhost/index.html") && own("http://tauri.localhost/"));
        for other in [
            "https://example.com/",
            "file:///etc/passwd",
            "tauri://evil/",
            "https://tauri.localhost.evil.com/",
            "data:text/html,x",
            "http://localhost:8000/",
        ] {
            assert!(!own(other), "{other}");
        }
    }
}
