from __future__ import annotations

import json
import re
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Dict, List, Optional, Tuple

from .models import CookieEntry, Platform


YOUTUBE_AUTH = {"__Secure-1PSID", "__Secure-3PSIDTS", "SAPISID", "SID", "SSID", "HSID", "APISID", "LOGIN_INFO"}
SPOTIFY_AUTH = {"sp_dc", "sp_key", "sp_t"}
SOUNDCLOUD_AUTH = {"oauth_token", "sc_anonymous_id"}


def _write_private_text(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)
    try:
        path.chmod(0o600)
    except OSError:
        pass


def detect_platform(domains: List[str]) -> Platform:
    joined = " ".join(d.lower() for d in domains)
    if "music.youtube.com" in joined:
        return Platform.YOUTUBE_MUSIC
    if "youtube.com" in joined or "youtu.be" in joined or "googlevideo" in joined:
        return Platform.YOUTUBE
    if "spotify.com" in joined or "scdn.co" in joined:
        return Platform.SPOTIFY
    if "soundcloud.com" in joined or "sndcdn.com" in joined:
        return Platform.SOUNDCLOUD
    if "bandcamp.com" in joined:
        return Platform.BANDCAMP
    return Platform.UNKNOWN


def parse_netscape(content: str) -> List[Tuple[str, str, str, bool, Optional[int], str, str]]:
    out = []
    for raw in content.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) < 7:
            continue
        domain, flag, path, secure, expiry, name, value = parts[:7]
        try:
            expiry_int = int(expiry) if expiry and expiry != "0" else None
        except ValueError:
            expiry_int = None
        out.append((
            domain,
            flag.upper() == "TRUE",
            path,
            secure.upper() == "TRUE",
            expiry_int,
            name,
            value,
        ))
    return out


def earliest_auth_expiry(parsed, auth_names: set) -> Optional[datetime]:
    expiries = []
    for _, _, _, _, expiry, name, _ in parsed:
        if name in auth_names and expiry:
            expiries.append(expiry)
    if not expiries:
        return None
    return datetime.fromtimestamp(min(expiries), tz=timezone.utc)


class CookieStore:
    def __init__(self, app_data: Path):
        self.dir = app_data / "cookies"
        self.dir.mkdir(parents=True, exist_ok=True)
        self.index_path = app_data / "cookies_index.json"
        self.entries: Dict[str, CookieEntry] = {}
        self._load_index()

    def _load_index(self) -> None:
        if not self.index_path.exists():
            return
        try:
            data = json.loads(self.index_path.read_text())
            for raw in data.get("entries", []):
                entry = CookieEntry.model_validate(raw)
                if (self.dir / entry.filename).exists():
                    self.entries[entry.id] = entry
        except Exception:
            pass

    def _save_index(self) -> None:
        data = {"entries": [e.model_dump(mode="json") for e in self.entries.values()]}
        _write_private_text(self.index_path, json.dumps(data, indent=2))

    def list(self) -> List[CookieEntry]:
        return sorted(self.entries.values(), key=lambda e: e.created_at, reverse=True)

    def add(self, label: str, content: str) -> CookieEntry:
        if not content.strip():
            raise ValueError("empty cookie content")
        parsed = parse_netscape(content)
        if not parsed:
            raise ValueError("not a valid Netscape cookies.txt file")

        domains = sorted({p[0].lstrip(".") for p in parsed})
        platform = detect_platform(domains)
        if platform == Platform.YOUTUBE or platform == Platform.YOUTUBE_MUSIC:
            auth = YOUTUBE_AUTH
        elif platform == Platform.SPOTIFY:
            auth = SPOTIFY_AUTH
        elif platform == Platform.SOUNDCLOUD:
            auth = SOUNDCLOUD_AUTH
        else:
            auth = set()

        expires_at = earliest_auth_expiry(parsed, auth) if auth else None

        entry = CookieEntry(
            label=label or platform.value,
            platform=platform,
            filename="",
            domains=domains,
            expires_at=expires_at,
            valid=True,
            last_checked=datetime.utcnow(),
        )
        entry.filename = f"{entry.id}.txt"
        path = self.dir / entry.filename
        if not content.lstrip().startswith("# Netscape"):
            content = "# Netscape HTTP Cookie File\n" + content
        _write_private_text(path, content)

        self.entries[entry.id] = entry
        self._save_index()
        return entry

    def remove(self, entry_id: str) -> bool:
        entry = self.entries.pop(entry_id, None)
        if not entry:
            return False
        path = self.dir / entry.filename
        if path.exists():
            path.unlink()
        self._save_index()
        return True

    def update_label(self, entry_id: str, label: str) -> Optional[CookieEntry]:
        entry = self.entries.get(entry_id)
        if not entry:
            return None
        entry.label = label
        self._save_index()
        return entry

    def revalidate(self) -> None:
        now = datetime.now(timezone.utc)
        for entry in self.entries.values():
            entry.last_checked = datetime.utcnow()
            if entry.expires_at and entry.expires_at < now:
                entry.valid = False
                entry.error = "expired"
            else:
                path = self.dir / entry.filename
                if not path.exists():
                    entry.valid = False
                    entry.error = "file missing"
                else:
                    entry.valid = True
                    entry.error = None
        self._save_index()

    def file_for(self, platform: Platform) -> Optional[Path]:
        candidates: List[CookieEntry] = []
        for e in self.entries.values():
            if not e.valid:
                continue
            if platform in (Platform.YOUTUBE, Platform.YOUTUBE_MUSIC) and e.platform in (
                Platform.YOUTUBE,
                Platform.YOUTUBE_MUSIC,
            ):
                candidates.append(e)
            elif e.platform == platform:
                candidates.append(e)

        if not candidates:
            return None
        candidates.sort(key=lambda e: (e.expires_at or datetime.max.replace(tzinfo=timezone.utc)), reverse=True)
        return self.dir / candidates[0].filename

    def has_active(self, platform: Platform) -> bool:
        return self.file_for(platform) is not None
