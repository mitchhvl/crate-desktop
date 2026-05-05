from __future__ import annotations

import asyncio
import logging
import re
import threading
from pathlib import Path
from typing import Callable, Dict, List, Optional, Tuple
from urllib.parse import urlparse

from .models import AudioFormat, Platform


log = logging.getLogger("crate.dl")


_ILLEGAL = re.compile(r'[<>:"/\\|?*\x00-\x1f]')


def sanitize_component(name: str, max_len: int = 200) -> str:
    if not name:
        return ""
    cleaned = _ILLEGAL.sub("_", name)
    cleaned = cleaned.rstrip(". ").strip()
    if len(cleaned) > max_len:
        cleaned = cleaned[:max_len].rstrip(". ").strip()
    return cleaned or "Unknown"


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
        return list(self._produced)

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

        def make_spotdl():
            return Spotdl(
                client_id=client_id,
                client_secret=client_secret,
                downloader_settings=downloader_settings,
            )

        spotdl = await asyncio.to_thread(make_spotdl)
        songs = await asyncio.to_thread(spotdl.search, [url])
        if not songs:
            return []

        total = len(songs)
        self._run_cb(
            phase="downloading",
            progress=0.0,
            playlist_total=total if total > 1 else None,
            playlist_index=0 if total > 1 else None,
        )

        files: List[str] = []
        for i, song in enumerate(songs):
            if self.cancel_event.is_set():
                break

            track_title = f"{getattr(song, 'artist', '') or ''} - {getattr(song, 'name', '') or ''}".strip(" -")
            self._run_cb(
                phase="downloading",
                progress=(i / total) * 100.0 if total else 0.0,
                title=getattr(song, "name", None),
                artist=getattr(song, "artist", None),
                playlist_index=(i + 1) if total > 1 else None,
                playlist_total=total if total > 1 else None,
                current_track_title=track_title or None,
            )
            try:
                _song, path = await asyncio.to_thread(spotdl.download, song)
                if path:
                    files.append(str(path))
            except Exception as exc:
                log.warning("spotdl failed for %s: %s", track_title, exc)

        if not self.cancel_event.is_set():
            self._run_cb(phase="converting", progress=99.0)
        return files
