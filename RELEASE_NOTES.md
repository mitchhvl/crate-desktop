# Crate v0.1.1

Crate is a native desktop downloader for DJs and collectors. It can queue downloads from YouTube, YouTube Music, Spotify, SoundCloud, and Bandcamp, and includes Shazam-based tracklist scanning for DJ sets.

## What's New

- Added GitHub release packaging for macOS, Windows, and Linux.
- Bundled `ffmpeg` and `ffprobe` into PyInstaller releases when available on the build runner.
- Fixed Spotify playlist downloads by avoiding fragile authenticated YouTube Music downloads.
- Added Spotify embed metadata parsing for public playlists, avoiding Spotify API rate limits for that path.
- Added fallback direct `yt-dlp` search downloads for Spotify tracks.
- Hardened local API access with loopback-only host/origin checks.
- Stored local settings and cookie files with private file permissions where supported.

## Notes

- Crate downloads audio from available public sources. Respect artist rights, platform terms, and local law.
- macOS builds are not notarized yet. You may need to allow the app in System Settings after first launch.
- Linux builds may still require desktop WebKit/GTK libraries from your distribution.
