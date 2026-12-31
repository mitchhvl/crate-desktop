//! The external programs Crate drives: yt-dlp, ffmpeg and a JavaScript runtime (which
//! yt-dlp needs for YouTube).
//!
//! Whatever is already installed is used. Anything missing or outdated can be fetched
//! from the project's own GitHub releases; every download is checked against its
//! SHA-256 before a single byte of it is unpacked or run.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::fsx::{ensure_private_dir, write_private};
use crate::process::{Cmd, capture};
use crate::util::hex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Ytdlp,
    Ffmpeg,
    Js,
}

impl ToolKind {
    pub const ALL: [Self; 3] = [Self::Ytdlp, Self::Ffmpeg, Self::Js];

    pub fn name(self) -> &'static str {
        match self {
            Self::Ytdlp => "yt-dlp",
            Self::Ffmpeg => "ffmpeg",
            Self::Js => "deno",
        }
    }

    /// Program names to look for, best first.
    fn programs(self) -> &'static [&'static str] {
        match self {
            Self::Ytdlp => &["yt-dlp"],
            Self::Ffmpeg => &["ffmpeg"],
            Self::Js => &["deno", "node", "qjs"],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tool {
    pub kind: ToolKind,
    /// `deno`, `node`, … as yt-dlp's `--js-runtimes` wants it.
    pub program: String,
    pub path: PathBuf,
    pub version: String,
    /// Installed by Crate rather than found on the system.
    pub managed: bool,
}

impl Tool {
    /// Comparable version: the numeric parts in order.
    fn rank(&self) -> Vec<u64> {
        version_numbers(&self.version)
    }

    /// Its age in days, once it is old enough that a newer one is worth having.
    ///
    /// Sites change all the time, and yt-dlp follows them with a release every few weeks.
    pub fn overdue(&self) -> Option<i64> {
        self.age_days().filter(|days| *days > 30)
    }

    /// Days since release, for tools that use their release date as version.
    fn age_days(&self) -> Option<i64> {
        let parts = self.rank();
        let [y, m, d, ..] = parts[..] else { return None };
        if self.kind != ToolKind::Ytdlp || !(2020..2100).contains(&y) {
            return None;
        }
        // Good enough for "this is about two months old".
        let days = |y: i64, m: i64, d: i64| y * 365 + y / 4 + (m * 306) / 10 + d;
        let today = version_numbers(&crate::util::utc_date_compact());
        let today = i64::try_from(*today.first()?).ok()?;
        let now = days(today / 10_000, today / 100 % 100, today % 100);
        Some((now - days(i64::try_from(y).ok()?, i64::try_from(m).ok()?, i64::try_from(d).ok()?)).max(0))
    }
}

fn version_numbers(version: &str) -> Vec<u64> {
    version.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Toolset {
    pub ytdlp: Option<Tool>,
    pub ffmpeg: Option<Tool>,
    pub js: Option<Tool>,
}

impl Toolset {
    pub fn get(&self, kind: ToolKind) -> Option<&Tool> {
        match kind {
            ToolKind::Ytdlp => self.ytdlp.as_ref(),
            ToolKind::Ffmpeg => self.ffmpeg.as_ref(),
            ToolKind::Js => self.js.as_ref(),
        }
    }

    fn set(&mut self, tool: Tool) {
        match tool.kind {
            ToolKind::Ytdlp => self.ytdlp = Some(tool),
            ToolKind::Ffmpeg => self.ffmpeg = Some(tool),
            ToolKind::Js => self.js = Some(tool),
        }
    }

    pub fn require(&self, kind: ToolKind) -> Result<&Tool> {
        self.get(kind).ok_or(Error::ToolMissing(kind.name()))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolView {
    pub kind: ToolKind,
    pub name: String,
    pub version: Option<String>,
    pub path: Option<String>,
    pub managed: bool,
    pub outdated: bool,
}

/// Where downloads come from. Tests point this at a local server.
#[derive(Clone)]
struct Sources {
    api: String,
    downloads: String,
    ffmpeg_hashes: &'static [(&'static str, &'static str, u64)],
    /// Folders to look for tools that are already installed.
    system: Vec<PathBuf>,
}

/// Static ffmpeg builds, pinned to one release with their published checksums.
const FFMPEG_TAG: &str = "b6.1.1";
const FFMPEG_HASHES: [(&str, &str, u64); 5] = [
    ("darwin-arm64", "8923876afa8db5585022d7860ec7e589af192f441c56793971276d450ed3bbfa", 19_246_198),
    ("darwin-x64", "929b375c1182d956c51f7ac25e0b2b0411fb01f6f407aa15c9758efeb4242106", 25_296_431),
    ("linux-arm64", "754a678672298bc68156adff58aa7385a592c2b30b1d0ae8750c45c915c4bac0", 25_568_691),
    ("linux-x64", "bfe8a8fc511530457b528c48d77b5737527b504a3797a9bc4866aeca69c2dffa", 29_354_986),
    ("win32-x64", "8883a3dffbd0a16cf4ef95206ea05283f78908dbfb118f73c83f4951dcc06d77", 29_581_307),
];

const MAX_DOWNLOAD: u64 = 300 << 20;
const MAX_UNPACKED: u64 = 1 << 30;

pub struct Tools {
    dir: PathBuf,
    cache_file: PathBuf,
    http: reqwest::Client,
    sources: Sources,
    current: RwLock<Arc<Toolset>>,
    ready: watch::Sender<bool>,
    installing: tokio::sync::Mutex<()>,
}

/// Remembers the version of a binary we already asked, keyed by its size and date, so a
/// normal start does not have to launch anything.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Known {
    len: u64,
    modified: u64,
    version: String,
}

impl Tools {
    pub fn new(dir: PathBuf, cache: &Path, http: reqwest::Client) -> Self {
        Self::with_sources(
            dir,
            cache,
            http,
            Sources {
                api: "https://api.github.com".into(),
                downloads: "https://github.com".into(),
                ffmpeg_hashes: &FFMPEG_HASHES,
                system: search_dirs(),
            },
        )
    }

    fn with_sources(dir: PathBuf, cache: &Path, http: reqwest::Client, sources: Sources) -> Self {
        Self {
            dir,
            cache_file: cache.join("tools.json"),
            http,
            sources,
            current: RwLock::new(Arc::default()),
            ready: watch::Sender::new(false),
            installing: tokio::sync::Mutex::default(),
        }
    }

    /// Use exactly these programs, without looking around.
    #[cfg(test)]
    pub fn fixed(dir: PathBuf, set: Toolset) -> Self {
        let tools = Self::new(dir.join("tools"), &dir, reqwest::Client::new());
        *tools.current.write().unwrap() = Arc::new(set);
        tools.ready.send_replace(true);
        tools
    }

    pub fn current(&self) -> Arc<Toolset> {
        self.current.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The tools, waiting for the first look around the system if that is still going on.
    pub async fn ready(&self) -> Arc<Toolset> {
        let mut ready = self.ready.subscribe();
        let _ = ready.wait_for(|r| *r).await;
        self.current()
    }

    pub fn view(&self) -> Vec<ToolView> {
        let set = self.current();
        ToolKind::ALL
            .iter()
            .map(|&kind| {
                let tool = set.get(kind);
                ToolView {
                    kind,
                    name: tool.map_or(kind.name().to_owned(), |t| t.program.clone()),
                    version: tool.map(|t| t.version.clone()),
                    path: tool.map(|t| t.path.display().to_string()),
                    managed: tool.is_some_and(|t| t.managed),
                    outdated: tool.and_then(Tool::overdue).is_some(),
                }
            })
            .collect()
    }

    /// Look for tools in Crate's own folder, on the PATH and in the usual places.
    pub async fn discover(&self) -> Arc<Toolset> {
        let cache: HashMap<PathBuf, Known> =
            std::fs::read(&self.cache_file).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default();
        let mut probes = tokio::task::JoinSet::new();
        for kind in ToolKind::ALL {
            for (preference, program) in kind.programs().iter().enumerate() {
                for (path, managed) in self.candidates(kind, program) {
                    let known = cache.get(&path).cloned();
                    probes.spawn(async move {
                        let (version, known) = probe(kind, program, &path, known).await?;
                        let tool = Tool { kind, program: (*program).to_owned(), path, version, managed };
                        Some((preference, tool, known))
                    });
                }
            }
        }
        let mut found = Vec::new();
        while let Some(result) = probes.join_next().await {
            found.extend(result.ok().flatten());
        }
        let fresh: HashMap<_, _> = found.iter().map(|(_, t, known)| (t.path.clone(), known.clone())).collect();
        if fresh != cache
            && let Ok(json) = serde_json::to_vec(&fresh)
            && let Err(err) = write_private(&self.cache_file, &json)
        {
            tracing::debug!("could not cache tool versions: {err}");
        }
        // Newest yt-dlp wins; otherwise the preferred program, then the newest version.
        found.sort_by(|(pa, a, _), (pb, b, _)| pa.cmp(pb).then_with(|| b.rank().cmp(&a.rank())));
        let mut set = Toolset::default();
        for (_, tool, _) in found.into_iter().rev() {
            set.set(tool);
        }
        for kind in ToolKind::ALL {
            match set.get(kind) {
                Some(t) => tracing::info!("{} {} at {}", t.program, t.version, t.path.display()),
                None => tracing::warn!("{} was not found", kind.name()),
            }
        }
        let set = Arc::new(set);
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = set.clone();
        self.ready.send_replace(true);
        set
    }

    fn candidates(&self, kind: ToolKind, program: &str) -> Vec<(PathBuf, bool)> {
        let file = format!("{program}{}", std::env::consts::EXE_SUFFIX);
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            let prefix = format!("{}-", kind.name());
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    out.push((entry.path().join(&file), true));
                }
            }
        }
        out.extend(self.sources.system.iter().map(|dir| (dir.join(&file), false)));
        let mut seen = std::collections::HashSet::new();
        // Homebrew, for one, links the same binary into several folders.
        out.retain(|(path, _)| is_trustworthy(path) && path.canonicalize().is_ok_and(|real| seen.insert(real)));
        out
    }

    /// Download and activate the newest version of a tool.
    pub async fn install(&self, kind: ToolKind, progress: impl Fn(f64) + Send + Sync) -> Result<Arc<Toolset>> {
        let _one_at_a_time = self.installing.lock().await;
        ensure_private_dir(&self.dir)?;
        let asset = self.asset(kind).await?;
        tracing::info!("installing {} {}", kind.name(), asset.version);
        let staging = tempfile::Builder::new()
            .prefix(".install-")
            .tempdir_in(&self.dir)
            .map_err(Error::io("could not prepare the installation"))?;
        let archive = staging.path().join("download");
        self.fetch(&asset, &archive, &progress).await?;

        let unpacked = staging.path().join("unpacked");
        let program = format!("{}{}", kind.name(), std::env::consts::EXE_SUFFIX);
        {
            let (archive, unpacked, program, pack) = (archive.clone(), unpacked.clone(), program.clone(), asset.pack);
            tokio::task::spawn_blocking(move || unpack(pack, &archive, &unpacked, &program))
                .await
                .map_err(|_| Error::invalid("unpacking was interrupted"))??;
        }
        // Prove that it runs on this machine before it replaces anything.
        let binary = unpacked.join(&program);
        if probe(kind, kind.name(), &binary, None).await.is_none() {
            return Err(Error::invalid(format!("The downloaded {} does not run on this computer.", kind.name())));
        }
        let target = self.dir.join(format!("{}-{}", kind.name(), asset.version));
        let previous = self.managed_dirs(kind);
        if target.exists() {
            std::fs::remove_dir_all(&target).map_err(Error::io("could not replace the old version"))?;
        }
        std::fs::rename(&unpacked, &target).map_err(Error::io("could not activate the new version"))?;
        for old in previous.into_iter().filter(|p| *p != target) {
            // May still be in use by a running download on Windows; it is retried next time.
            let _ = std::fs::remove_dir_all(old);
        }
        Ok(self.discover().await)
    }

    fn managed_dirs(&self, kind: ToolKind) -> Vec<PathBuf> {
        let prefix = format!("{}-", kind.name());
        std::fs::read_dir(&self.dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn asset(&self, kind: ToolKind) -> Result<Asset> {
        let unsupported = || Error::invalid(format!("There is no ready-made {} for this computer.", kind.name()));
        if kind == ToolKind::Ffmpeg {
            let platform = ffmpeg_platform().ok_or_else(unsupported)?;
            let (_, sha256, size) =
                self.sources.ffmpeg_hashes.iter().find(|(p, ..)| *p == platform).ok_or_else(unsupported)?;
            return Ok(Asset {
                version: FFMPEG_TAG.into(),
                url: format!(
                    "{}/eugeneware/ffmpeg-static/releases/download/{FFMPEG_TAG}/ffmpeg-{platform}.gz",
                    self.sources.downloads
                ),
                sha256: (*sha256).into(),
                size: *size,
                pack: Pack::Gzip,
            });
        }
        let (repo, name) = match kind {
            ToolKind::Ytdlp => ("yt-dlp/yt-dlp", ytdlp_asset()),
            _ => ("denoland/deno", deno_asset()),
        };
        let name = name.ok_or_else(unsupported)?;

        #[derive(Deserialize)]
        struct Release {
            tag_name: String,
            assets: Vec<ReleaseAsset>,
        }
        #[derive(Deserialize)]
        struct ReleaseAsset {
            name: String,
            size: u64,
            digest: Option<String>,
        }
        let release: Release = self
            .http
            .get(format!("{}/repos/{repo}/releases/latest", self.sources.api))
            .header("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(Error::http("GitHub"))?
            .json()
            .await
            .map_err(Error::http("GitHub"))?;
        let version = release.tag_name.trim_start_matches('v').to_owned();
        let sane = !version.is_empty()
            && version.len() < 40
            && version.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            && !version.contains("..");
        let asset = release.assets.into_iter().find(|a| a.name == name).filter(|_| sane).ok_or_else(unsupported)?;
        let sha256 = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| Error::invalid("GitHub did not provide a checksum, so nothing was installed."))?
            .to_ascii_lowercase();
        Ok(Asset {
            url: format!("{}/{repo}/releases/download/{}/{name}", self.sources.downloads, release.tag_name),
            version,
            sha256,
            size: asset.size,
            pack: Pack::Zip,
        })
    }

    async fn fetch(&self, asset: &Asset, to: &Path, progress: &(impl Fn(f64) + Send + Sync)) -> Result<()> {
        if asset.size > MAX_DOWNLOAD {
            return Err(Error::invalid("The download is larger than expected, so it was not started."));
        }
        let mut response = self
            .http
            .get(&asset.url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(Error::http("GitHub"))?;
        let mut file = std::fs::File::create(to).map_err(Error::io("could not save the download"))?;
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        loop {
            let chunk = tokio::time::timeout(Duration::from_secs(30), response.chunk())
                .await
                .map_err(|_| Error::Http { service: "GitHub", status: None, message: "the download stalled".into() })?
                .map_err(Error::http("GitHub"))?;
            let Some(chunk) = chunk else { break };
            done += chunk.len() as u64;
            if done > asset.size {
                break;
            }
            hasher.update(&chunk);
            file.write_all(&chunk).map_err(Error::io("could not save the download"))?;
            progress(done as f64 / asset.size.max(1) as f64);
        }
        if done != asset.size || hex(&hasher.finalize()) != asset.sha256 {
            return Err(Error::invalid(
                "The download does not match its checksum and was thrown away. Please try again.",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Pack {
    Zip,
    Gzip,
}

struct Asset {
    version: String,
    url: String,
    sha256: String,
    size: u64,
    pack: Pack,
}

fn ytdlp_asset() -> Option<&'static str> {
    // The unpacked variants: the single-file ones extract themselves on every start,
    // which costs about a second per download.
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", _) => Some("yt-dlp_macos.zip"),
        ("windows", "x86_64") => Some("yt-dlp_win.zip"),
        ("windows", "aarch64") => Some("yt-dlp_win_arm64.zip"),
        ("linux", "x86_64") => Some("yt-dlp_linux.zip"),
        ("linux", "aarch64") => Some("yt-dlp_linux_aarch64.zip"),
        _ => None,
    }
}

fn deno_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("deno-aarch64-apple-darwin.zip"),
        ("macos", "x86_64") => Some("deno-x86_64-apple-darwin.zip"),
        ("windows", "x86_64") => Some("deno-x86_64-pc-windows-msvc.zip"),
        ("windows", "aarch64") => Some("deno-aarch64-pc-windows-msvc.zip"),
        ("linux", "x86_64") => Some("deno-x86_64-unknown-linux-gnu.zip"),
        ("linux", "aarch64") => Some("deno-aarch64-unknown-linux-gnu.zip"),
        _ => None,
    }
}

fn ffmpeg_platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        // Windows on ARM runs the x64 build through its built-in emulation.
        ("windows", _) => Some("win32-x64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        _ => None,
    }
}

/// Unpack an archive whose checksum has already been verified. Still treats it as
/// hostile: nothing may end up outside `dir`.
fn unpack(pack: Pack, archive: &Path, dir: &Path, program: &str) -> Result<()> {
    let context = "could not unpack the download";
    let file = std::fs::File::open(archive).map_err(Error::io(context))?;
    std::fs::create_dir_all(dir).map_err(Error::io(context))?;
    if pack == Pack::Gzip {
        let mut out = std::fs::File::create(dir.join(program)).map_err(Error::io(context))?;
        let mut unzipped = flate2::read::GzDecoder::new(std::io::BufReader::new(file)).take(MAX_UNPACKED);
        std::io::copy(&mut unzipped, &mut out).map_err(Error::io(context))?;
        return make_executable(&dir.join(program));
    }
    let bad = |e: zip::result::ZipError| Error::invalid(format!("{context}: {e}"));
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(bad)?;
    let mut total = 0u64;
    let mut links = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(bad)?;
        let name =
            entry.enclosed_name().ok_or_else(|| Error::invalid(format!("{context}: it contains an unsafe path")))?;
        // "yt-dlp_macos" and friends are renamed to plain "yt-dlp".
        let is_program = name.components().count() == 1
            && name.file_stem().is_some_and(|s| {
                let s = s.to_string_lossy();
                s == program.trim_end_matches(".exe") || (s.starts_with("yt-dlp") && program.starts_with("yt-dlp"))
            })
            && !entry.is_dir();
        let target = dir.join(if is_program { Path::new(program) } else { name.as_path() });
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(Error::io(context))?;
            continue;
        }
        total += entry.size();
        if total > MAX_UNPACKED {
            return Err(Error::invalid(format!("{context}: it is unreasonably large")));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(Error::io(context))?;
        }
        if entry.is_symlink() {
            let mut to = String::new();
            entry.by_ref().take(4096).read_to_string(&mut to).map_err(Error::io(context))?;
            links.push((target, name, PathBuf::from(to)));
            continue;
        }
        let mode = entry.unix_mode().unwrap_or(0o644);
        let mut out = std::fs::File::create(&target).map_err(Error::io(context))?;
        let limit = entry.size();
        std::io::copy(&mut entry.by_ref().take(limit), &mut out).map_err(Error::io(context))?;
        drop(out);
        if is_program || mode & 0o111 != 0 {
            make_executable(&target)?;
        }
    }
    // Links come last, so no file can be written *through* one of them.
    for (target, name, to) in links {
        if !stays_inside(&name, &to) {
            return Err(Error::invalid(format!("{context}: it contains a link to somewhere else")));
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&to, &target).map_err(Error::io(context))?;
        #[cfg(not(unix))]
        let _ = target;
    }
    Ok(())
}

/// Would a link called `name` pointing at `to` stay inside the archive's own folder?
fn stays_inside(name: &Path, to: &Path) -> bool {
    use std::path::Component;
    let mut depth = name.components().count() as i64 - 1;
    to.components().all(|c| {
        match c {
            Component::Normal(_) => depth += 1,
            Component::ParentDir => depth -= 1,
            Component::CurDir => {}
            _ => return false,
        }
        depth >= 0
    })
}

fn make_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .map_err(Error::io("could not make the program executable"))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Apps started from the Dock or Start menu do not get the PATH a terminal has, so the
/// usual installation folders are listed explicitly.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let home = dirs::home_dir();
    let mut add = |p: PathBuf| dirs.push(p);
    if cfg!(windows) {
        if let Some(home) = &home {
            add(home.join("scoop").join("shims"));
            add(home.join(".deno").join("bin"));
        }
        if let Some(local) = dirs::data_local_dir() {
            add(local.join("Microsoft").join("WinGet").join("Links"));
        }
        // Not C:\ffmpeg or C:\ProgramData: any user can create a folder there. If one of
        // those is on the PATH, somebody has chosen to trust it.
        add(r"C:\Program Files\ffmpeg\bin".into());
        add(r"C:\Program Files\nodejs".into());
    } else {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin", "/usr/bin", "/snap/bin"] {
            add(dir.into());
        }
        if let Some(home) = &home {
            add(home.join(".local/bin"));
            add(home.join(".deno/bin"));
        }
    }
    dirs.retain(|d| d.is_absolute());
    dirs
}

/// Never run a program that any other user of this computer could have put there.
fn is_trustworthy(path: &Path) -> bool {
    let Ok(real) = path.canonicalize() else { return false };
    let Ok(meta) = real.metadata() else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let open_to_all = |mode: u32| mode & 0o002 != 0;
        let dir_ok = real.parent().and_then(|p| p.metadata().ok()).is_some_and(|d| !open_to_all(d.mode()));
        if open_to_all(meta.mode()) || meta.mode() & 0o111 == 0 || !dir_ok {
            return false;
        }
    }
    true
}

/// Ask a binary for its version, unless it is one we already know.
async fn probe(kind: ToolKind, program: &str, path: &Path, known: Option<Known>) -> Option<(String, Known)> {
    let meta = path.canonicalize().and_then(|p| p.metadata()).ok()?;
    let len = meta.len();
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    if let Some(known) = known.filter(|k| k.len == len && k.modified == modified) {
        return Some((known.version.clone(), known));
    }
    let flag = match program {
        "ffmpeg" => "-version",
        "qjs" => "--help",
        _ => "--version",
    };
    let cmd = Cmd::new(path).arg(flag);
    // The first start of a freshly installed program can take long: the system scans it.
    let out = capture(&cmd, &CancellationToken::new(), Duration::from_secs(60), 1 << 20).await.ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &out.stderr;
    let version = parse_version(kind, program, &text)?;
    if !out.status.success() && program != "qjs" {
        return None;
    }
    Some((version.clone(), Known { len, modified, version }))
}

fn parse_version(kind: ToolKind, program: &str, output: &str) -> Option<String> {
    let first = output.lines().next()?.trim();
    let version = match (kind, program) {
        (ToolKind::Ytdlp, _) => first,
        (ToolKind::Ffmpeg, _) => {
            // Some minimal builds leave out the MP3 encoder; those are of no use here.
            if output.contains("configuration:") && !output.contains("--enable-libmp3lame") {
                return None;
            }
            first.strip_prefix("ffmpeg version ")?.split_whitespace().next()?
        }
        (_, "deno") => first.strip_prefix("deno ")?.split_whitespace().next()?,
        (_, "node") => first.strip_prefix('v')?,
        _ => first.rsplit(' ').next()?,
    };
    let numbers = version_numbers(version);
    let new_enough = match program {
        "yt-dlp" => numbers.first().is_some_and(|y| *y >= 2025),
        "deno" => numbers.first().is_some_and(|v| *v >= 2),
        "node" => numbers.first().is_some_and(|v| *v >= 22),
        _ => !version.is_empty(),
    };
    (new_enough && version.len() < 80).then(|| version.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_understood() {
        let v = |k, p, o| parse_version(k, p, o);
        assert_eq!(v(ToolKind::Ytdlp, "yt-dlp", "2026.11.23\n").as_deref(), Some("2026.11.23"));
        assert_eq!(v(ToolKind::Ytdlp, "yt-dlp", "2023.01.01\n"), None);
        assert_eq!(
            v(ToolKind::Ffmpeg, "ffmpeg", "ffmpeg version 9.0.2 Copyright\nconfiguration: --enable-libmp3lame")
                .as_deref(),
            Some("9.0.2")
        );
        assert_eq!(v(ToolKind::Ffmpeg, "ffmpeg", "ffmpeg version 7 x\nconfiguration: --disable-all"), None);
        assert_eq!(v(ToolKind::Js, "deno", "deno 2.9.8 (stable, release)").as_deref(), Some("2.9.8"));
        assert_eq!(v(ToolKind::Js, "deno", "deno 1.40.0"), None);
        assert_eq!(v(ToolKind::Js, "node", "v26.12.0").as_deref(), Some("26.12.0"));
        assert_eq!(v(ToolKind::Js, "node", "v18.1.0"), None);
    }

    #[test]
    fn newer_versions_rank_higher() {
        let tool = |v: &str| Tool {
            kind: ToolKind::Ytdlp,
            program: "yt-dlp".into(),
            path: PathBuf::new(),
            version: v.into(),
            managed: false,
        };
        assert!(tool("2026.11.23").rank() > tool("2026.9.30").rank());
        assert!(tool("2020.01.01").overdue().unwrap() > 365 * 5);
        assert_eq!(tool("2099.01.01").overdue(), None);
    }

    #[test]
    fn links_may_not_leave_the_folder() {
        let ok = |n: &str, t: &str| stays_inside(Path::new(n), Path::new(t));
        assert!(ok("_internal/Python", "Python.framework/Versions/3.13/Python"));
        assert!(ok("a/b/link", "../other"));
        assert!(!ok("link", "../x"));
        assert!(!ok("a/link", "../../x"));
        assert!(!ok("a/link", "b/../../../x"));
        assert!(!ok("link", "/etc/passwd"));
    }

    #[cfg(unix)]
    mod install {
        use super::*;
        use std::io::Cursor;
        use zip::write::SimpleFileOptions;

        const SCRIPT: &str = "#!/bin/sh\necho 2099.01.02\n";

        fn zip_with(files: &[(&str, &str, u32)], links: &[(&str, &str)]) -> Vec<u8> {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for (name, body, mode) in files {
                zip.start_file(*name, SimpleFileOptions::default().unix_permissions(*mode)).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            for (name, to) in links {
                zip.add_symlink(*name, *to, SimpleFileOptions::default()).unwrap();
            }
            zip.finish().unwrap().into_inner()
        }

        /// A GitHub look-alike that serves one release with one archive.
        async fn serve(archive: Vec<u8>, digest: Option<String>) -> (Tools, tempfile::TempDir) {
            let name = ytdlp_asset().unwrap();
            let digest = digest.map(|d| format!(r#","digest":"sha256:{d}""#)).unwrap_or_default();
            let release = format!(
                r#"{{"tag_name":"2099.01.02","assets":[{{"name":"{name}","size":{}{digest}}}]}}"#,
                archive.len()
            );
            let base = crate::testing::serve(move |request| {
                if request.path.starts_with("/repos/yt-dlp/yt-dlp/releases/latest") {
                    crate::testing::Reply::json(&release)
                } else if request.path.ends_with(name) {
                    crate::testing::Reply::bytes(archive.clone())
                } else {
                    crate::testing::Reply::status(404)
                }
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            // Pretend an older version is installed on the system.
            let system = dir.path().join("system");
            std::fs::create_dir(&system).unwrap();
            std::fs::write(system.join("yt-dlp"), "#!/bin/sh\necho 2026.01.01\n").unwrap();
            make_executable(&system.join("yt-dlp")).unwrap();
            let sources =
                Sources { api: base.clone(), downloads: base, ffmpeg_hashes: &FFMPEG_HASHES, system: vec![system] };
            let tools = Tools::with_sources(dir.path().join("tools"), dir.path(), reqwest::Client::new(), sources);
            (tools, dir)
        }

        fn sha(data: &[u8]) -> String {
            hex(&Sha256::digest(data))
        }

        #[tokio::test]
        async fn a_verified_download_is_activated() {
            let archive = zip_with(
                &[("yt-dlp_test", SCRIPT, 0o755), ("_internal/lib.txt", "data", 0o644)],
                &[("_internal/current", "lib.txt")],
            );
            let digest = sha(&archive);
            let (tools, _dir) = serve(archive, Some(digest)).await;
            let set = tools.install(ToolKind::Ytdlp, |_| {}).await.unwrap();
            let tool = set.ytdlp.as_ref().unwrap();
            assert!(tool.managed, "the newest version wins over an installed one");
            assert_eq!(tool.version, "2099.01.02");
            let root = tool.path.parent().unwrap();
            assert_eq!(std::fs::read_to_string(root.join("_internal/current")).unwrap(), "data");
            let left: Vec<_> = std::fs::read_dir(&tools.dir).unwrap().flatten().map(|e| e.file_name()).collect();
            assert_eq!(left.len(), 1, "no staging folders left: {left:?}");
        }

        #[tokio::test]
        async fn a_wrong_or_missing_checksum_installs_nothing() {
            let archive = zip_with(&[("yt-dlp_test", SCRIPT, 0o755)], &[]);
            for digest in [Some("0".repeat(64)), None, Some("nonsense".into())] {
                let (tools, _dir) = serve(archive.clone(), digest).await;
                assert!(tools.install(ToolKind::Ytdlp, |_| {}).await.is_err());
                assert_eq!(std::fs::read_dir(&tools.dir).unwrap().count(), 0);
            }
        }

        #[tokio::test]
        async fn hostile_archives_are_refused() {
            for archive in [
                zip_with(&[("yt-dlp_test", SCRIPT, 0o755)], &[("evil", "../../../../etc")]),
                zip_with(&[("yt-dlp_test", SCRIPT, 0o755)], &[("evil", "/etc/passwd")]),
                zip_with(&[("yt-dlp_test", SCRIPT, 0o755), ("../../escaped", "x", 0o644)], &[]),
                b"not a zip at all".to_vec(),
            ] {
                let digest = sha(&archive);
                let (tools, dir) = serve(archive, Some(digest)).await;
                assert!(tools.install(ToolKind::Ytdlp, |_| {}).await.is_err());
                assert!(!dir.path().join("escaped").exists());
                assert_eq!(std::fs::read_dir(&tools.dir).unwrap().count(), 0);
            }
        }

        #[tokio::test]
        async fn a_program_that_does_not_run_is_not_activated() {
            let archive = zip_with(&[("yt-dlp_test", "#!/bin/sh\nexit 1\n", 0o755)], &[]);
            let digest = sha(&archive);
            let (tools, _dir) = serve(archive, Some(digest)).await;
            let err = tools.install(ToolKind::Ytdlp, |_| {}).await.err().unwrap();
            assert!(err.to_string().contains("does not run"), "{err}");
        }

        #[test]
        fn programs_others_can_change_are_ignored() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("yt-dlp");
            std::fs::write(&bin, SCRIPT).unwrap();
            let chmod = |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
            chmod(&bin, 0o755);
            assert!(is_trustworthy(&bin));
            chmod(&bin, 0o757);
            assert!(!is_trustworthy(&bin));
            chmod(&bin, 0o755);
            chmod(dir.path(), 0o777);
            assert!(!is_trustworthy(&bin));
        }
    }
}
