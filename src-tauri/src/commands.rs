//! What the window can ask for. Each command is a thin layer over the engine: check the
//! input, pass it on, and turn an error into a sentence for the user.
//!
//! The window never gets to name a file or a program. It refers to downloads by number,
//! and only links to the services Crate works with can be opened.

use std::path::PathBuf;
use std::sync::Arc;

use crate_core::engine::{Accounts, Added, Engine, Event, Snapshot, Source};
use crate_core::logs::LogLine;
use crate_core::model::{Entry, LibraryPage, Shelf};
use crate_core::naming::is_package;
use crate_core::platform::{Link, Platform};
use crate_core::playlists::{CopyId, Everything, Forecast, Hits, Order, PairId, RowView, Service};
use crate_core::queue::{JobId, Options, TrackView};
use crate_core::scan::ScanId;
use crate_core::settings::{Settings, SettingsPatch};
use crate_core::source::AudioSource;
use crate_core::tools::{ToolKind, ToolView};
use crate_core::{Error, Result};
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;

use crate::signin;

type Handle<'a> = State<'a, Arc<Engine>>;

/// An error as the window sees it.
#[derive(Debug, Serialize)]
pub struct Failure {
    message: String,
    /// The user stopped it themselves, so there is nothing to complain about.
    cancelled: bool,
}

impl From<Error> for Failure {
    fn from(err: Error) -> Self {
        Self { cancelled: matches!(err, Error::Cancelled), message: err.to_string() }
    }
}

type Reply<T = ()> = Result<T, Failure>;

/// Show a page in the user's browser.
fn browse(url: &str) -> Result<()> {
    tauri_plugin_opener::open_url(url, None::<&str>)
        .map_err(|err| Error::invalid(format!("Could not open your browser: {err}")))
}

/// Show a file in Finder or Explorer, or open a folder. A disk can take its time to
/// answer, so this does not happen on a thread that other work depends on.
pub async fn show_in_files(path: PathBuf) -> Result<()> {
    let work = move || {
        let result = if path.is_dir() && !is_package(&path.to_string_lossy()) {
            tauri_plugin_opener::open_path(&path, None::<&str>)
        } else if path.exists() {
            tauri_plugin_opener::reveal_item_in_dir(&path)
        } else {
            return Err(Error::invalid(format!("{} is not there (any more).", path.display())));
        };
        result.map_err(|err| Error::invalid(format!("Could not open {}: {err}", path.display())))
    };
    tauri::async_runtime::spawn_blocking(work).await.map_err(|_| Error::invalid("Could not open the folder."))?
}

#[tauri::command]
pub async fn subscribe(engine: Handle<'_>, events: Channel<Event>) -> Reply<Snapshot> {
    Ok(engine
        .subscribe(move |event| {
            let _ = events.send(event);
        })
        .await)
}

// ---- Downloads -----------------------------------------------------------------------

/// Which service a pasted link belongs to.
#[tauri::command]
pub async fn detect(text: String) -> Platform {
    text.split_whitespace().next().and_then(|t| Link::parse(t).ok()).map_or(Platform::Unknown, |l| l.platform)
}

#[tauri::command]
pub async fn add_links(engine: Handle<'_>, text: String, options: Options) -> Reply<Added> {
    Ok(engine.add_links(&text, &options).await?)
}

#[tauri::command]
pub async fn search(engine: Handle<'_>, source: Source, query: String) -> Reply<Vec<Entry>> {
    Ok(engine.search(source, &query).await?)
}

/// Search in the user's own playlists there.
#[tauri::command]
pub async fn search_own(engine: Handle<'_>, source: Source, query: String, thorough: bool) -> Reply<Hits> {
    Ok(engine.search_own(source, &query, thorough).await)
}

#[tauri::command]
pub async fn shelf(engine: Handle<'_>, source: Source, shelf: Shelf, cursor: Option<String>) -> Reply<LibraryPage> {
    Ok(engine.shelf(source, shelf, cursor.as_deref()).await?)
}

#[tauri::command]
pub async fn cancel_job(engine: Handle<'_>, id: JobId) -> Reply {
    Ok(engine.queue.cancel(id)?)
}

#[tauri::command]
pub async fn retry_job(engine: Handle<'_>, id: JobId, source: Option<AudioSource>) -> Reply {
    Ok(engine.queue.retry(id, source)?)
}

/// Get the tracks that were downloaded before too, if they are not in the folder any more.
#[tauri::command]
pub async fn download_again(engine: Handle<'_>, id: JobId) -> Reply {
    Ok(engine.queue.download_again(id)?)
}

/// Read a list once more, and get what was added to it.
#[tauri::command]
pub async fn look_for_new(engine: Handle<'_>, id: JobId) -> Reply {
    Ok(engine.queue.look_for_new(id)?)
}

#[tauri::command]
pub async fn clear_finished(engine: Handle<'_>) -> Reply {
    engine.queue.clear_finished();
    Ok(())
}

#[tauri::command]
pub async fn watch_job(engine: Handle<'_>, id: JobId) -> Reply<Vec<TrackView>> {
    Ok(engine.queue.watch(id)?)
}

#[tauri::command]
pub async fn unwatch_job(engine: Handle<'_>, id: JobId) -> Reply {
    engine.queue.unwatch(id);
    Ok(())
}

#[tauri::command]
pub async fn reveal_job(engine: Handle<'_>, id: JobId, track: Option<usize>) -> Reply {
    Ok(show_in_files(engine.queue.location(id, track)?).await?)
}

/// Show the list that was made for DJ software.
#[tauri::command]
pub async fn reveal_playlist(engine: Handle<'_>, id: JobId) -> Reply {
    Ok(show_in_files(engine.queue.playlist_file(id)?).await?)
}

#[tauri::command]
pub async fn open_job_source(engine: Handle<'_>, id: JobId) -> Reply {
    Ok(browse(&engine.queue.source_url(id)?)?)
}

// ---- DJ sets -------------------------------------------------------------------------

#[tauri::command]
pub async fn start_scan(engine: Handle<'_>, url: String, chunk_seconds: u32) -> Reply<ScanId> {
    Ok(engine.scanner.start(&url, chunk_seconds)?)
}

#[tauri::command]
pub async fn cancel_scan(engine: Handle<'_>, id: ScanId) -> Reply {
    Ok(engine.scanner.cancel(id)?)
}

#[tauri::command]
pub async fn remove_scan(engine: Handle<'_>, id: ScanId) -> Reply {
    engine.scanner.remove(id);
    Ok(())
}

#[tauri::command]
pub async fn queue_scan(engine: Handle<'_>, id: ScanId, tracks: Vec<usize>, options: Options) -> Reply<Added> {
    Ok(engine.add_scan(id, &tracks, &options).await?)
}

#[tauri::command]
pub async fn open_scan_track(engine: Handle<'_>, id: ScanId, track: usize) -> Reply {
    Ok(browse(&engine.scan_track_link(id, track)?)?)
}

// ---- Playlists -----------------------------------------------------------------------

/// Compare two playlists. Nothing changes until the user has confirmed.
#[tauri::command]
pub async fn copy_playlist(engine: Handle<'_>, order: Order) -> Reply<CopyId> {
    Ok(engine.copier.start(&order).await?)
}

/// Copy the tracks in these rows, and leave the others out from now on.
#[tauri::command]
pub async fn confirm_copy(engine: Handle<'_>, id: CopyId, chosen: Vec<usize>) -> Reply {
    Ok(engine.copier.confirm(id, &chosen)?)
}

#[tauri::command]
pub async fn retry_copy(engine: Handle<'_>, id: CopyId) -> Reply {
    Ok(engine.copier.retry(id)?)
}

#[tauri::command]
pub async fn cancel_copy(engine: Handle<'_>, id: CopyId) -> Reply {
    Ok(engine.copier.cancel(id)?)
}

#[tauri::command]
pub async fn remove_copy(engine: Handle<'_>, id: CopyId) -> Reply {
    Ok(engine.copier.remove(id)?)
}

#[tauri::command]
pub async fn watch_copy(engine: Handle<'_>, id: CopyId) -> Reply<Vec<RowView>> {
    Ok(engine.copier.watch(id)?)
}

#[tauri::command]
pub async fn unwatch_copy(engine: Handle<'_>, id: CopyId) -> Reply {
    engine.copier.unwatch(id);
    Ok(())
}

/// Bring two playlists that belong together up to date.
#[tauri::command]
pub async fn sync_pair(engine: Handle<'_>, id: PairId) -> Reply<CopyId> {
    Ok(engine.copier.sync(id)?)
}

/// What would happen to which playlist, if all of them were copied?
#[tauri::command]
pub async fn forecast(engine: Handle<'_>, order: Everything) -> Reply<Vec<Forecast>> {
    Ok(engine.copier.forecast(&order).await?)
}

/// Copy all playlists of one service to others.
#[tauri::command]
pub async fn sync_everything(engine: Handle<'_>, order: Everything) -> Reply {
    Ok(engine.copier.sync_everything(&order)?)
}

/// Bring everything up to date that was copied before.
#[tauri::command]
pub async fn sync_all(engine: Handle<'_>) -> Reply {
    Ok(engine.copier.sync_all()?)
}

#[tauri::command]
pub async fn sync_route(engine: Handle<'_>, from: Service, to: Service) -> Reply {
    Ok(engine.copier.sync_route((from, to))?)
}

/// Should playlists the user makes from now on come along?
#[tauri::command]
pub async fn follow_route(engine: Handle<'_>, from: Service, to: Service, on: bool) -> Reply {
    Ok(engine.copier.follow((from, to), on).await?)
}

/// Forget that playlists at two services belong together. The playlists stay as they are.
#[tauri::command]
pub async fn remove_route(engine: Handle<'_>, from: Service, to: Service) -> Reply {
    Ok(engine.copier.remove_route((from, to))?)
}

#[tauri::command]
pub async fn cancel_round(engine: Handle<'_>) -> Reply {
    engine.copier.cancel_round();
    Ok(())
}

#[tauri::command]
pub async fn close_round(engine: Handle<'_>) -> Reply {
    Ok(engine.copier.close_round()?)
}

#[tauri::command]
pub async fn update_pair(engine: Handle<'_>, id: PairId, both_ways: bool) -> Reply {
    Ok(engine.copier.set_both_ways(id, both_ways)?)
}

/// Forget that two playlists belong together. The playlists themselves stay as they are.
#[tauri::command]
pub async fn remove_pair(engine: Handle<'_>, id: PairId) -> Reply {
    Ok(engine.copier.remove_pair(id)?)
}

// ---- Settings ------------------------------------------------------------------------

#[tauri::command]
pub async fn update_settings(engine: Handle<'_>, patch: SettingsPatch) -> Reply<Settings> {
    Ok(engine.update_settings(patch).await?)
}

/// Let the user choose the download folder. `None` when they change their mind.
#[tauri::command]
pub async fn pick_folder(app: AppHandle, engine: Handle<'_>) -> Reply<Option<Settings>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Where should Crate save your music?")
        .set_directory(&engine.core.settings.get().download_dir)
        .pick_folder(move |folder| {
            let _ = tx.send(folder);
        });
    let Some(folder) = rx.await.ok().flatten() else { return Ok(None) };
    let folder = folder.into_path().map_err(|_| Error::invalid("That folder cannot be used."))?;
    let patch = SettingsPatch { download_dir: Some(folder.to_string_lossy().into_owned()), ..Default::default() };
    Ok(Some(engine.update_settings(patch).await?))
}

/// How many songs Crate remembers having downloaded.
#[tauri::command]
pub async fn history_size(engine: Handle<'_>) -> Reply<usize> {
    Ok(engine.history_size().await)
}

#[tauri::command]
pub async fn forget_history(engine: Handle<'_>) -> Reply {
    Ok(engine.forget_history().await?)
}

#[tauri::command]
pub async fn open_folder(engine: Handle<'_>) -> Reply {
    Ok(show_in_files(engine.download_dir().await?).await?)
}

// ---- Accounts ------------------------------------------------------------------------

#[tauri::command]
pub async fn accounts(engine: Handle<'_>) -> Reply<Accounts> {
    Ok(engine.accounts().await)
}

#[derive(Serialize)]
pub struct CookiesAdded {
    accounts: Accounts,
    warning: Option<String>,
    ignored: usize,
}

/// Sign in to a site in a window of its own. Returns once the user is signed in.
#[tauri::command]
pub async fn site_login(app: AppHandle, engine: Handle<'_>, platform: Platform) -> Reply<Accounts> {
    signin::sign_in(&app, &engine, platform).await?;
    Ok(engine.accounts().await)
}

#[tauri::command]
pub async fn add_cookies(engine: Handle<'_>, platform: Platform, text: String) -> Reply<CookiesAdded> {
    let report = engine.add_cookies(platform, &text).await?;
    Ok(CookiesAdded { accounts: engine.accounts().await, warning: report.warning, ignored: report.ignored })
}

#[tauri::command]
pub async fn remove_cookies(engine: Handle<'_>, platform: Platform) -> Reply<Accounts> {
    engine.remove_cookies(platform)?;
    Ok(engine.accounts().await)
}

#[tauri::command]
pub async fn set_spotify(engine: Handle<'_>, id: String, secret: String) -> Reply<Accounts> {
    engine.set_spotify(&id, &secret).await?;
    Ok(engine.accounts().await)
}

#[tauri::command]
pub async fn remove_spotify(engine: Handle<'_>) -> Reply<Accounts> {
    engine.remove_spotify().await?;
    Ok(engine.accounts().await)
}

/// Returns once the user has finished signing in on Spotify's own page.
#[tauri::command]
pub async fn spotify_login(engine: Handle<'_>, client_id: String) -> Reply<Accounts> {
    engine.spotify_login(&client_id, browse).await?;
    Ok(engine.accounts().await)
}

/// Returns once the user has finished signing in on TIDAL's own page.
#[tauri::command]
pub async fn tidal_login(
    engine: Handle<'_>,
    client_id: String,
    redirect_uri: String,
    scopes: Vec<String>,
) -> Reply<Accounts> {
    engine.tidal_login(&client_id, &redirect_uri, scopes, browse).await?;
    Ok(engine.accounts().await)
}

#[tauri::command]
pub async fn tidal_paste(engine: Handle<'_>, address: String) -> Reply {
    Ok(engine.core.tidal.account.paste(&address)?)
}

/// Show the sign-in page once more, for when the browser tab is gone.
#[tauri::command]
pub async fn login_reopen(app: AppHandle, engine: Handle<'_>, platform: Platform) -> Reply {
    if signin::show(&app, platform) {
        return Ok(());
    }
    let page = engine.account(platform)?.login_page().ok_or(Error::NotFound("This sign-in"))?;
    Ok(browse(&page)?)
}

#[tauri::command]
pub async fn login_cancel(app: AppHandle, engine: Handle<'_>, platform: Platform) -> Reply {
    if signin::cancel(&app, platform) {
        return Ok(());
    }
    engine.account(platform)?.cancel_login();
    Ok(())
}

#[tauri::command]
pub async fn logout(engine: Handle<'_>, platform: Platform) -> Reply<Accounts> {
    engine.sign_out(platform).await?;
    Ok(engine.accounts().await)
}

// ---- Tools and logs ------------------------------------------------------------------

#[tauri::command]
pub async fn tools(engine: Handle<'_>) -> Reply<Vec<ToolView>> {
    Ok(engine.tools().await)
}

#[tauri::command]
pub async fn install_tool(engine: Handle<'_>, kind: ToolKind) -> Reply<Vec<ToolView>> {
    Ok(engine.install_tool(kind).await?)
}

#[tauri::command]
pub async fn watch_logs(engine: Handle<'_>, on: bool) -> Reply<Vec<LogLine>> {
    Ok(engine.watch_logs(on))
}

#[tauri::command]
pub async fn clear_logs(engine: Handle<'_>) -> Reply {
    engine.core.logs.clear();
    Ok(())
}

// ---- Links ---------------------------------------------------------------------------

#[tauri::command]
pub async fn open_link(engine: Handle<'_>, url: String) -> Reply {
    Ok(browse(&engine.checked_link(&url)?)?)
}

/// Pages the app itself refers to.
const HELP: [(&str, &str); 5] = [
    ("spotify", "https://developer.spotify.com/dashboard"),
    ("tidal", "https://developer.tidal.com/dashboard"),
    ("tidal_terms", "https://developer.tidal.com/documentation/guidelines/guidelines-developer-terms"),
    ("tidal_forum", "https://github.com/orgs/tidal-music/discussions"),
    ("cookies", "https://github.com/yt-dlp/yt-dlp/wiki/FAQ#how-do-i-pass-cookies-to-yt-dlp"),
];

#[tauri::command]
pub async fn open_help(topic: String) -> Reply {
    let (_, url) = HELP.iter().find(|(name, _)| *name == topic).ok_or(Error::NotFound("This page"))?;
    Ok(browse(url)?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    #[test]
    fn every_help_link_leads_somewhere() {
        let page = include_str!("../../ui/index.html");
        let used: BTreeSet<_> = page.split("data-help=\"").skip(1).filter_map(|rest| rest.split('"').next()).collect();
        assert_eq!(used, super::HELP.iter().map(|(name, _)| *name).collect());
    }
}
