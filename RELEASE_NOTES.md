# Crate v0.1.2

Crate is a native desktop downloader for DJs and collectors. It queues downloads from YouTube, YouTube Music, Spotify, SoundCloud, and Bandcamp, and includes Shazam-based tracklist scanning for DJ sets.

## What's New

- Fixed large Spotify playlist downloads: Crate now pages through Spotify playlist and album metadata instead of stopping at the first 100 tracks.
- Added a pre-download folder scan for Spotify playlists so existing `Artist - Title` files are skipped and only new tracks are added to the target folder.
- Added per-track `exists` status in playlist drill-downs so skipped duplicates are visible instead of looking like missing work.
- Remade the desktop UI with a more native, polished look, including dark/light mode, refined controls, and smoother transitions.
- Updated the bundled app icon for macOS, Windows, and Linux so release builds use the new Crate logo.
- Kept the local/offline app posture: bundled frontend assets, stricter localhost security headers, and private storage for settings/cookies.
- Improved Spotify reliability with Web API metadata first, embed fallback second, and direct yt-dlp search fallback for track downloads.

## Notes

- Crate downloads audio from available sources. Respect artist rights, platform terms, and local law.
- macOS builds are not notarized yet. You may need to allow the app in System Settings after first launch.
- Linux builds may still require desktop WebKit/GTK libraries from your distribution.
