from __future__ import annotations

import asyncio
import html as html_lib
import json
import logging
import re
import threading
import unicodedata
from pathlib import Path
from typing import Callable, Dict, List, Optional, Tuple
from urllib.parse import urlparse

from .models import AudioFormat, Platform


log = logging.getLogger("crate.dl")


_ILLEGAL = re.compile(r'[<>:"/\\|?*\x00-\x1f]')
_AUDIO_EXTS = {".mp3", ".m4a", ".flac", ".opus", ".wav", ".ogg", ".aac"}
SPOTDL_TRACK_TIMEOUT_SECONDS = 90
YTDLP_SEARCH_FALLBACK_TIMEOUT_SECONDS = 120


def sanitize_component(name: str, max_len: int = 200) -> str:
    if not name:
        return ""
    cleaned = _ILLEGAL.sub("_", name)
    cleaned = cleaned.rstrip(". ").strip()
    if len(cleaned) > max_len:
        cleaned = cleaned[:max_len].rstrip(". ").strip()
    return cleaned or "Unknown"


def _normal_song_key(value: str) -> str:
    decomposed = unicodedata.normalize("NFKD", value or "")
    asciiish = "".join(ch for ch in decomposed if not unicodedata.combining(ch))
    return re.sub(r"[^a-z0-9]+", "", asciiish.lower())


def _stem_variants(stem: str) -> List[str]:
    variants = [stem]
    without_track_number = re.sub(r"^\s*\d{1,4}\s*[-._)\]]\s*", "", stem)
    without_track_number = re.sub(r"^\s*\d{1,4}\s+", "", without_track_number)
    if without_track_number != stem:
        variants.append(without_track_number)
    return variants


def detect_platform(url: str) -> Platform:
    try:
        parsed = urlparse(url.strip())
    except Exception:
        return Platform.UNKNOWN
    host = (parsed.netloc or "").lower()
    path = (parsed.path or "").lower()

    if "music.youtube.com" in host:
        return Platform.YOUTUBE_MUSIC
    if host.endswith("youtube.com") or host == "youtu.be" or host.endswith(".youtu.be"):
        return Platform.YOUTUBE
    if "spotify.com" in host or url.startswith("spotify:"):
        return Platform.SPOTIFY
    if "soundcloud.com" in host:
        return Platform.SOUNDCLOUD
    if "bandcamp.com" in host or path.endswith(".bandcamp.com"):
        return Platform.BANDCAMP
    return Platform.UNKNOWN


def _format_speed(b_per_s: Optional[float]) -> Optional[str]:
    if not b_per_s:
        return None
    units = ["B/s", "KiB/s", "MiB/s", "GiB/s"]
    idx = 0
    val = float(b_per_s)
    while val >= 1024 and idx < len(units) - 1:
        val /= 1024
        idx += 1
    return f"{val:.1f} {units[idx]}"


def _format_eta(seconds: Optional[float]) -> Optional[str]:
    if seconds is None:
        return None
    s = int(seconds)
    if s < 60:
        return f"{s}s"
    m, s = divmod(s, 60)
    if m < 60:
        return f"{m}m {s:02d}s"
    h, m = divmod(m, 60)
    return f"{h}h {m:02d}m"


class YtCancelled(Exception):
    pass


class SpotifyDownloadError(RuntimeError):
    pass


class SpotifySongRef:
    def __init__(self, artist: str, name: str) -> None:
        self.artist = artist
        self.name = name


class YtDlpDownloader:
    def __init__(
        self,
        download_dir: Path,
        cookie_file: Optional[Path],
        fmt: AudioFormat,
        bitrate: int,
        embed_cover: bool,
        fragment_downloads: int,
        sleep_min: float,
        sleep_max: float,
        loop: asyncio.AbstractEventLoop,
        progress_cb: Callable,
        cancel_event: threading.Event,
    ) -> None:
        self.download_dir = download_dir
        self.cookie_file = cookie_file
        self.fmt = fmt
        self.bitrate = bitrate
        self.embed_cover = embed_cover
        self.fragment_downloads = fragment_downloads
        self.sleep_min = sleep_min
        self.sleep_max = sleep_max
        self.loop = loop
        self.progress_cb = progress_cb
        self.cancel_event = cancel_event
        self._produced: List[str] = []

    def _run_cb(self, **kwargs) -> None:
        try:
            asyncio.run_coroutine_threadsafe(self.progress_cb(**kwargs), self.loop)
        except Exception as exc:
            log.warning("progress callback failed: %s", exc)

    def _progress_hook(self, d: Dict) -> None:
        if self.cancel_event.is_set():
            raise YtCancelled("cancelled")
        info = d.get("info_dict") or {}
        playlist_index = info.get("playlist_index")
        playlist_total = info.get("n_entries")
        playlist_title = info.get("playlist") or info.get("playlist_title")
        track_title = info.get("track") or info.get("title")
        artist = info.get("artist") or info.get("uploader")
        thumbnail = info.get("thumbnail")
        webpage_url = info.get("webpage_url") or info.get("original_url") or info.get("url")

        status = d.get("status")
        if status == "downloading":
            total = d.get("total_bytes") or d.get("total_bytes_estimate") or 0
            done = d.get("downloaded_bytes") or 0
            pct = (done / total * 100.0) if total else 0.0
            self._run_cb(
                phase="downloading",
                progress=pct,
                speed=_format_speed(d.get("speed")),
                eta=_format_eta(d.get("eta")),
                title=track_title,
                artist=artist,
                playlist_title=playlist_title,
                playlist_index=playlist_index,
                playlist_total=playlist_total,
                current_track_title=track_title,
                thumbnail_url=thumbnail,
                source_url=webpage_url,
            )
        elif status == "finished":
            # Per-track completion event for playlists
            self._run_cb(
                phase="converting",
                progress=99.0,
                title=track_title,
                artist=artist,
                playlist_title=playlist_title,
                playlist_index=playlist_index,
                playlist_total=playlist_total,
                child_completed={
                    "index": playlist_index,
                    "title": track_title,
                    "artist": artist,
                    "source_url": webpage_url,
                },
            )

    def _postprocessor_hook(self, d: Dict) -> None:
        if self.cancel_event.is_set():
            raise YtCancelled("cancelled")
        if d.get("status") == "finished":
            info = d.get("info_dict") or {}
            filepath = info.get("filepath") or info.get("_filename")
            if filepath:
                self._produced.append(str(filepath))
            # Surface actual quality when ffmpeg post-processing finishes
            actual_codec = info.get("acodec") or info.get("ext")
            abr = info.get("abr") or info.get("tbr")
            asr = info.get("asr")
            self._run_cb(
                phase="quality",
                actual_codec=str(actual_codec) if actual_codec else None,
                actual_bitrate_kbps=int(abr) if abr else None,
                sample_rate=int(asr) if asr else None,
                child_file=str(filepath) if filepath else None,
                child_index=info.get("playlist_index"),
            )

    def _build_outtmpl(self, subfolder: Optional[str]) -> str:
        base = self.download_dir
        if subfolder:
            base = base / sanitize_component(subfolder)
        base.mkdir(parents=True, exist_ok=True)
        playlist_part = "%(playlist|)s/" if False else ""
        return str(
            base
            / "%(playlist_title&{}/|)s%(artist,uploader|Unknown)s - %(track,title)s.%(ext)s"
        )

    def _postprocessors(self) -> List[Dict]:
        codec = self.fmt.value
        if codec == "m4a":
            codec = "m4a"
        pps: List[Dict] = [
            {
                "key": "FFmpegExtractAudio",
                "preferredcodec": codec,
                "preferredquality": str(self.bitrate) if self.fmt not in (AudioFormat.FLAC, AudioFormat.WAV) else "0",
            }
        ]
        if self.embed_cover and self.fmt in (AudioFormat.MP3, AudioFormat.M4A, AudioFormat.FLAC):
            pps.append({"key": "FFmpegMetadata", "add_metadata": True})
            pps.append({"key": "EmbedThumbnail", "already_have_thumbnail": False})
        else:
            pps.append({"key": "FFmpegMetadata", "add_metadata": True})
        return pps

    def _build_opts(self, subfolder: Optional[str]) -> Dict:
        self._capture_logger = _CapturingLogger()
        opts: Dict = {
            "format": "bestaudio/best",
            "outtmpl": self._build_outtmpl(subfolder),
            "windowsfilenames": True,
            "restrictfilenames": False,
            "noplaylist": False,
            "ignoreerrors": False,
            "concurrent_fragment_downloads": max(1, min(int(self.fragment_downloads), 16)),
            "writethumbnail": self.embed_cover and self.fmt in (AudioFormat.MP3, AudioFormat.M4A, AudioFormat.FLAC),
            "postprocessors": self._postprocessors(),
            "progress_hooks": [self._progress_hook],
            "postprocessor_hooks": [self._postprocessor_hook],
            "quiet": True,
            "no_warnings": True,
            "logger": self._capture_logger,
        }
        if self.sleep_max > 0:
            opts["sleep_interval"] = self.sleep_min
            opts["max_sleep_interval"] = self.sleep_max
        if self.cookie_file and Path(self.cookie_file).exists():
            opts["cookiefile"] = str(self.cookie_file)
        return opts

    def _resolved_produced_files(self) -> List[str]:
        resolved: List[str] = []
        seen = set()
        target_ext = self.fmt.value
        for raw in self._produced:
            p = Path(raw)
            candidates = [p]
            if target_ext:
                candidates.append(p.with_suffix(f".{target_ext}"))
            candidates.extend(p.with_suffix(ext) for ext in (".mp3", ".m4a", ".flac", ".opus", ".wav"))

            chosen = next((c for c in candidates if c.exists()), p)
            key = str(chosen)
            if key not in seen:
                resolved.append(key)
                seen.add(key)
        return resolved

    async def download(self, url: str, subfolder: Optional[str]) -> List[str]:
        from yt_dlp import YoutubeDL  # local import to keep startup fast

        opts = self._build_opts(subfolder)

        def run() -> None:
            with YoutubeDL(opts) as ydl:
                ydl.download([url])

        try:
            await asyncio.to_thread(run)
        except Exception:
            # Surface captured log lines so the UI can show *why*
            tail = self._capture_logger.tail() if hasattr(self, "_capture_logger") else ""
            if tail:
                self._run_cb(phase="error_log", error_log=tail)
            raise
        return self._resolved_produced_files()

    def error_log(self) -> str:
        return self._capture_logger.tail() if hasattr(self, "_capture_logger") else ""


class _SilentLogger:
    def debug(self, msg):
        pass

    def warning(self, msg):
        pass

    def error(self, msg):
        log.error("yt-dlp: %s", msg)


class _CapturingLogger:
    """yt-dlp logger that captures the last ~40 lines so we can show error context."""
    def __init__(self, max_lines: int = 40) -> None:
        self.max_lines = max_lines
        self._lines: List[str] = []

    def _push(self, msg: str) -> None:
        if not msg:
            return
        for line in str(msg).splitlines():
            line = line.strip()
            if not line:
                continue
            self._lines.append(line)
            if len(self._lines) > self.max_lines:
                self._lines = self._lines[-self.max_lines:]

    def debug(self, msg): pass
    def info(self, msg): self._push(msg)
    def warning(self, msg): self._push(f"WARN: {msg}")
    def error(self, msg):
        log.error("yt-dlp: %s", msg)
        self._push(f"ERROR: {msg}")

    def tail(self) -> str:
        return "\n".join(self._lines)


class SpotdlDownloader:
    def __init__(
        self,
        download_dir: Path,
        cookie_file: Optional[Path],
        fmt: AudioFormat,
        bitrate: int,
        client_id: str,
        client_secret: str,
        loop: asyncio.AbstractEventLoop,
        progress_cb: Callable,
        cancel_event: threading.Event,
    ) -> None:
        self.download_dir = download_dir
        self.cookie_file = cookie_file
        self.fmt = fmt
        self.bitrate = bitrate
        self.client_id = client_id
        self.client_secret = client_secret
        self.loop = loop
        self.progress_cb = progress_cb
        self.cancel_event = cancel_event

    def _run_cb(self, **kwargs) -> None:
        try:
            asyncio.run_coroutine_threadsafe(self.progress_cb(**kwargs), self.loop)
        except Exception as exc:
            log.warning("progress callback failed: %s", exc)

    @staticmethod
    def _song_key(song) -> str:
        artist = getattr(song, "artist", "") or ""
        title = getattr(song, "name", "") or getattr(song, "title", "") or ""
        return _normal_song_key(f"{artist} - {title}")

    @staticmethod
    def _existing_audio_by_song_key(directory: Path) -> Dict[str, Path]:
        found: Dict[str, Path] = {}
        if not directory.exists():
            return found
        for path in directory.rglob("*"):
            if not path.is_file() or path.suffix.lower() not in _AUDIO_EXTS:
                continue
            for variant in _stem_variants(path.stem):
                key = _normal_song_key(variant)
                if key and key not in found:
                    found[key] = path
        return found

    @staticmethod
    def _spotify_entity(url: str) -> Optional[Tuple[str, str]]:
        raw = url.strip()
        if raw.startswith("spotify:"):
            parts = [p for p in raw.split(":") if p]
            for idx, part in enumerate(parts):
                if part in {"playlist", "album", "track"} and idx + 1 < len(parts):
                    return part, parts[idx + 1].split("?", 1)[0]
            return None

        parsed = urlparse(raw)
        if "open.spotify.com" not in (parsed.netloc or "").lower():
            return None
        parts = [p for p in (parsed.path or "").split("/") if p]
        for idx, part in enumerate(parts):
            if part in {"playlist", "album", "track"} and idx + 1 < len(parts):
                return part, parts[idx + 1].split("?", 1)[0]
        return None

    async def _songs_from_spotify_api(
        self,
        url: str,
        client_id: str,
        client_secret: str,
    ) -> Tuple[List[SpotifySongRef], Optional[str]]:
        entity = self._spotify_entity(url)
        if not entity:
            return [], None
        entity_type, entity_id = entity

        def fetch() -> Tuple[List[SpotifySongRef], Optional[str]]:
            import httpx

            songs: List[SpotifySongRef] = []

            def add_track(track: Optional[Dict], fallback_artist: str = "") -> None:
                if not track:
                    return
                if track.get("type") and track.get("type") != "track":
                    return
                title = (track.get("name") or track.get("title") or "").strip()
                artists = track.get("artists") or []
                artist = ", ".join(
                    (a.get("name") or "").strip()
                    for a in artists
                    if isinstance(a, dict) and (a.get("name") or "").strip()
                ).strip()
                artist = artist or fallback_artist.strip()
                if title and artist:
                    songs.append(SpotifySongRef(artist=artist, name=title))

            timeout = httpx.Timeout(20.0, connect=10.0)
            with httpx.Client(timeout=timeout, headers={"User-Agent": "Crate/0.1"}) as client:
                token_response = client.post(
                    "https://accounts.spotify.com/api/token",
                    data={"grant_type": "client_credentials"},
                    auth=(client_id, client_secret),
                )
                token_response.raise_for_status()
                token = token_response.json().get("access_token")
                if not token:
                    return [], None

                headers = {"Authorization": f"Bearer {token}"}
                api_base = "https://api.spotify.com/v1"

                if entity_type == "track":
                    response = client.get(f"{api_base}/tracks/{entity_id}", headers=headers)
                    response.raise_for_status()
                    track = response.json()
                    add_track(track)
                    album = track.get("album") or {}
                    return songs, album.get("name") or None

                if entity_type == "album":
                    meta_response = client.get(f"{api_base}/albums/{entity_id}", headers=headers)
                    meta_response.raise_for_status()
                    meta = meta_response.json()
                    title = meta.get("name") or None
                    fallback_artist = ", ".join(
                        (a.get("name") or "").strip()
                        for a in (meta.get("artists") or [])
                        if isinstance(a, dict) and (a.get("name") or "").strip()
                    )
                    next_url: Optional[str] = f"{api_base}/albums/{entity_id}/tracks?limit=50&offset=0"
                    seen_pages = set()
                    while next_url and next_url not in seen_pages:
                        seen_pages.add(next_url)
                        response = client.get(next_url, headers=headers)
                        response.raise_for_status()
                        page = response.json()
                        for track in page.get("items") or []:
                            add_track(track, fallback_artist)
                        next_url = page.get("next")
                    return songs, title

                meta_response = client.get(
                    f"{api_base}/playlists/{entity_id}",
                    headers=headers,
                    params={"fields": "name"},
                )
                meta_response.raise_for_status()
                title = meta_response.json().get("name") or None

                next_url = f"{api_base}/playlists/{entity_id}/tracks?limit=100&offset=0"
                seen_pages = set()
                while next_url and next_url not in seen_pages:
                    seen_pages.add(next_url)
                    response = client.get(next_url, headers=headers)
                    response.raise_for_status()
                    page = response.json()
                    for item in page.get("items") or []:
                        add_track((item or {}).get("track"))
                    next_url = page.get("next")
                return songs, title

        return await asyncio.to_thread(fetch)

    async def _download_with_ytdlp_search(self, query: str, subfolder: Optional[str]) -> Optional[str]:
        from yt_dlp import YoutubeDL

        out_dir = self.download_dir
        if subfolder:
            out_dir = out_dir / sanitize_component(subfolder)
        out_dir.mkdir(parents=True, exist_ok=True)

        filename = sanitize_component(query)
        outtmpl = str(out_dir / f"{filename}.%(ext)s")
        produced: List[str] = []

        codec = self.fmt.value
        opts: Dict = {
            "format": "bestaudio/best",
            "outtmpl": outtmpl,
            "windowsfilenames": True,
            "restrictfilenames": False,
            "noplaylist": True,
            "ignoreerrors": False,
            "quiet": True,
            "no_warnings": True,
            "noprogress": True,
            "max_downloads": 1,
            "postprocessors": [
                {
                    "key": "FFmpegExtractAudio",
                    "preferredcodec": codec,
                    "preferredquality": str(self.bitrate) if self.fmt not in (AudioFormat.FLAC, AudioFormat.WAV) else "0",
                },
                {"key": "FFmpegMetadata", "add_metadata": True},
            ],
        }

        def postprocessor_hook(d: Dict) -> None:
            if self.cancel_event.is_set():
                raise YtCancelled("cancelled")
            if d.get("status") == "finished":
                info = d.get("info_dict") or {}
                path = info.get("filepath") or info.get("_filename")
                if path:
                    produced.append(str(path))

        opts["postprocessor_hooks"] = [postprocessor_hook]

        def run() -> None:
            from yt_dlp.utils import MaxDownloadsReached

            with YoutubeDL(opts) as ydl:
                try:
                    ydl.download([f"ytsearch1:{query}"])
                except MaxDownloadsReached:
                    pass

        await asyncio.wait_for(asyncio.to_thread(run), timeout=YTDLP_SEARCH_FALLBACK_TIMEOUT_SECONDS)

        candidates: List[Path] = []
        for raw in produced:
            p = Path(raw)
            candidates.extend([p, p.with_suffix(f".{codec}")])
        candidates.extend(out_dir.glob(f"{filename}.*"))
        for candidate in candidates:
            if candidate.exists() and candidate.is_file():
                return str(candidate)
        return None

    async def _songs_from_spotify_embed(self, url: str) -> Tuple[List[SpotifySongRef], Optional[str]]:
        parsed = urlparse(url)
        if "open.spotify.com" not in parsed.netloc:
            return [], None
        parts = [p for p in parsed.path.split("/") if p]
        if len(parts) < 2:
            return [], None

        entity_type, entity_id = parts[0], parts[1]
        if entity_type not in {"playlist", "album", "track"}:
            return [], None

        embed_url = f"https://open.spotify.com/embed/{entity_type}/{entity_id}"

        def fetch() -> str:
            import httpx

            headers = {"User-Agent": "Mozilla/5.0 Crate/0.1"}
            with httpx.Client(follow_redirects=True, timeout=15.0, headers=headers) as client:
                response = client.get(embed_url)
                response.raise_for_status()
                return response.text

        text = await asyncio.to_thread(fetch)
        match = re.search(r'<script id="__NEXT_DATA__" type="application/json">(.*?)</script>', text, re.S)
        if not match:
            return [], None

        data = json.loads(html_lib.unescape(match.group(1)))
        entity = data["props"]["pageProps"]["state"]["data"]["entity"]
        playlist_title = entity.get("name") or entity.get("title")
        tracks = entity.get("trackList") or []
        if not tracks and entity.get("type") == "track":
            tracks = [entity]

        songs: List[SpotifySongRef] = []
        for track in tracks:
            title = (track.get("title") or "").strip()
            artist = (track.get("subtitle") or "").replace("\xa0", " ").strip()
            if title and artist:
                songs.append(SpotifySongRef(artist=artist, name=title))
        return songs, playlist_title

    async def download(self, url: str, subfolder: Optional[str]) -> List[str]:
        from spotdl import Spotdl
        from spotdl.utils.config import DEFAULT_CONFIG

        out_dir = self.download_dir
        if subfolder:
            out_dir = out_dir / sanitize_component(subfolder)
        out_dir.mkdir(parents=True, exist_ok=True)

        client_id = self.client_id.strip() or DEFAULT_CONFIG.get("client_id", "5f573c9620494bae87890c0f08a60293")
        client_secret = self.client_secret.strip() or DEFAULT_CONFIG.get("client_secret", "212476d9b0f3472eaa762d90b19b0ba8")

        downloader_settings: Dict = {
            "output": str(out_dir / "{artist} - {title}.{output-ext}"),
            "format": self.fmt.value if self.fmt != AudioFormat.M4A else "m4a",
            "bitrate": f"{self.bitrate}k" if self.fmt not in (AudioFormat.FLAC, AudioFormat.WAV) else "auto",
            "threads": 1,
            "scan_for_songs": False,
            "overwrite": "skip",
            "print_errors": False,
            "simple_tui": True,
            "headless": True,
            "log_level": "ERROR",
        }
        if self.cookie_file and Path(self.cookie_file).exists():
            downloader_settings["cookie_file"] = str(self.cookie_file)

        class ExistingSpotifyClientSpotdl:
            def __init__(self, settings: Dict) -> None:
                from spotdl.download.downloader import Downloader

                self.downloader = Downloader(settings=settings)

            def search(self, query: List[str]):
                from spotdl.utils.search import parse_query

                settings = self.downloader.settings
                return parse_query(
                    query=query,
                    threads=settings["threads"],
                    use_ytm_data=settings["ytm_data"],
                    playlist_numbering=settings["playlist_numbering"],
                    album_type=settings["album_type"],
                    playlist_retain_track_cover=settings["playlist_retain_track_cover"],
                )

            def download(self, song):
                return self.downloader.download_song(song)

        def make_spotdl(settings: Dict):
            try:
                return Spotdl(
                    client_id=client_id,
                    client_secret=client_secret,
                    downloader_settings=settings,
                )
            except Exception as exc:
                if "spotify client has already been initialized" not in str(exc).lower():
                    raise
                return ExistingSpotifyClientSpotdl(settings)

        spotdl = None
        has_cookie_fallback = bool(downloader_settings.get("cookie_file"))

        playlist_title = None
        songs: List[SpotifySongRef] = []
        try:
            songs, playlist_title = await self._songs_from_spotify_api(url, client_id, client_secret)
            if songs:
                log.info("spotify api resolved %s track(s) for %s", len(songs), url)
        except Exception as exc:
            log.warning("spotify api metadata failed: %s", exc)

        try:
            if not songs:
                songs, playlist_title = await self._songs_from_spotify_embed(url)
        except Exception as exc:
            log.warning("spotify embed metadata failed: %s", exc)
            songs = []

        if not songs:
            spotdl = await asyncio.to_thread(make_spotdl, downloader_settings)
            songs = await asyncio.to_thread(spotdl.search, [url])
        if not songs:
            return []

        total = len(songs)
        self._run_cb(
            phase="downloading",
            progress=0.0,
            playlist_total=total if total > 1 else None,
            playlist_index=0 if total > 1 else None,
            playlist_title=playlist_title,
        )

        existing_by_key = self._existing_audio_by_song_key(out_dir)
        if existing_by_key:
            log.info("spotify folder scan found %s existing audio file(s) in %s", len(existing_by_key), out_dir)

        files: List[str] = []
        failures: List[str] = []
        skipped_existing = 0
        for i, song in enumerate(songs):
            if self.cancel_event.is_set():
                break

            track_title = f"{getattr(song, 'artist', '') or ''} - {getattr(song, 'name', '') or ''}".strip(" -")
            child_index = i + 1
            song_key = self._song_key(song)
            self._run_cb(
                phase="downloading",
                progress=(i / total) * 100.0 if total else 0.0,
                title=getattr(song, "name", None),
                artist=getattr(song, "artist", None),
                playlist_index=child_index if total > 1 else None,
                playlist_total=total if total > 1 else None,
                playlist_title=playlist_title,
                current_track_title=track_title or None,
            )
            existing_path = existing_by_key.get(song_key)
            if existing_path:
                skipped_existing += 1
                self._run_cb(
                    phase="child_skipped",
                    progress=((i + 1) / total) * 100.0 if total else 100.0,
                    playlist_index=child_index,
                    playlist_total=total if total > 1 else None,
                    playlist_title=playlist_title,
                    title=getattr(song, "name", None),
                    artist=getattr(song, "artist", None),
                    current_track_title=track_title or None,
                    file=str(existing_path),
                )
                continue

            try:
                async def download_current_settings():
                    return await asyncio.wait_for(
                        asyncio.to_thread(spotdl.download, song),
                        timeout=SPOTDL_TRACK_TIMEOUT_SECONDS,
                    )

                async def download_without_cookie():
                    old_cookie = spotdl.downloader.settings.get("cookie_file")
                    spotdl.downloader.settings["cookie_file"] = None
                    try:
                        return await download_current_settings()
                    finally:
                        spotdl.downloader.settings["cookie_file"] = old_cookie

                path = None
                if track_title and not self.cancel_event.is_set():
                    try:
                        path = await self._download_with_ytdlp_search(track_title, subfolder)
                    except Exception as exc:
                        log.warning("direct yt-dlp search failed for %s: %s", track_title, exc)

                try:
                    if not path and spotdl is not None:
                        _song, path = await download_current_settings()
                except Exception:
                    if spotdl is None or not has_cookie_fallback or self.cancel_event.is_set():
                        raise
                    log.info("spotdl retrying %s without YouTube cookies", track_title)
                    _song, path = await download_without_cookie()

                if not path and spotdl is not None and has_cookie_fallback and not self.cancel_event.is_set():
                    log.info("spotdl returned no file for %s; retrying without YouTube cookies", track_title)
                    _song, path = await download_without_cookie()

                if not path and track_title and not self.cancel_event.is_set():
                    log.info("spotdl returned no file for %s; retrying with direct yt-dlp search", track_title)
                    path = await self._download_with_ytdlp_search(track_title, subfolder)

                if path:
                    files.append(str(path))
                    if song_key:
                        existing_by_key[song_key] = Path(path)
                    self._run_cb(
                        phase="child_complete",
                        playlist_index=child_index,
                        playlist_total=total if total > 1 else None,
                        title=getattr(song, "name", None),
                        artist=getattr(song, "artist", None),
                        file=str(path),
                    )
                else:
                    msg = "spotdl returned no output file"
                    failures.append(f"{track_title or f'track {child_index}'}: {msg}")
                    self._run_cb(
                        phase="child_failed",
                        playlist_index=child_index,
                        playlist_total=total if total > 1 else None,
                        title=getattr(song, "name", None),
                        artist=getattr(song, "artist", None),
                        error=msg,
                    )
            except asyncio.TimeoutError:
                msg = f"timed out after {SPOTDL_TRACK_TIMEOUT_SECONDS} seconds"
                log.warning("spotdl timed out for %s", track_title)
                failures.append(f"{track_title or f'track {child_index}'}: {msg}")
                self._run_cb(
                    phase="child_failed",
                    playlist_index=child_index,
                    playlist_total=total if total > 1 else None,
                    title=getattr(song, "name", None),
                    artist=getattr(song, "artist", None),
                    error=msg,
                )
            except Exception as exc:
                msg = str(exc) or exc.__class__.__name__
                log.warning("spotdl failed for %s: %s", track_title, msg)
                failures.append(f"{track_title or f'track {child_index}'}: {msg}")
                self._run_cb(
                    phase="child_failed",
                    playlist_index=child_index,
                    playlist_total=total if total > 1 else None,
                    title=getattr(song, "name", None),
                    artist=getattr(song, "artist", None),
                    error=msg,
                )

        if skipped_existing:
            log.info("spotify folder scan skipped %s existing track(s)", skipped_existing)

        if failures:
            summary = f"{len(failures)} of {total} Spotify track(s) failed"
            details = "\n".join(failures[-25:])
            self._run_cb(phase="error_log", error=summary, error_log=details)
            if not files and not self.cancel_event.is_set():
                raise SpotifyDownloadError(f"{summary}. Last error: {failures[-1]}")

        if not self.cancel_event.is_set():
            self._run_cb(phase="converting", progress=99.0)
        return files
