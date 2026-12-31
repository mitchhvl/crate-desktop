# Crate v0.4.0

Crate has been rewritten from scratch in Rust. It does everything it did before, a lot faster, and a good deal more: it measures BPM and key, works with TIDAL and Deezer, and keeps your playlists the same on every service you use. (Versions 0.2 and 0.3 were never published.)

## New

- **BPM and key in every file.** Crate measures them from the music itself, in about a tenth of a second per track. Artists, remixer, album, label, genre, year, ISRC and cover art go in as well, in the fields where DJ software looks for them.
- **AIFF** as a format, with tags and cover art. WAV files now have those too.
- **TIDAL and Deezer.** Search them, paste their links, or sign in and queue your own playlists, albums and liked tracks. As with Spotify, the audio itself comes from elsewhere: these services do not let other apps download their music.
- **You choose where the audio comes from**: YouTube Music, YouTube, SoundCloud, or the best match of all three. Crate shows how good each source is with the accounts you have connected. It asks at the first download and remembers your choice if you want it to.
- **All your playlists on every service.** Crate copies them between Spotify, TIDAL, Deezer, YouTube Music and SoundCloud, in one direction or both. After that, *Sync all* only looks at what has changed, and takes new playlists along. You can also copy a single one, and see what Crate found before anything changes. It never removes a track.
- **Search your own playlists** from the search bar: by name, and by the tracks in them.
- **Only what is new.** Add a playlist again and Crate skips what it downloaded before, also if you renamed or moved the files since. If nothing is new, that takes less than a second.
- **A playlist file with every list**, which rekordbox and other DJ software can import. All tracks come in at once and in the right order.
- **Sign in with one click.** Crate opens the page of the service and notices when you are done, also for YouTube, SoundCloud and Deezer. A `cookies.txt` still works, but you should seldom need it. Dots show at a glance where you are signed in, and Crate tells you when a service does not accept your sign-in any more.
- **YouTube Premium and SoundCloud Go+ are recognised**, and Crate shows the quality you get with them.
- **Better matches.** Crate compares artist, title, version and length. If it finds nothing good enough it says so, instead of saving a cover version or a live recording.
- **Crate finds or installs what it needs.** It uses the yt-dlp, ffmpeg and JavaScript runtime you already have, or fetches them with one click, so a broken site no longer means waiting for a new version of Crate.

## Faster

Measured on the same Mac (M4 Pro) and connection, both versions with the same yt-dlp:

| | v0.1.2 | v0.4.0 |
|---|---|---|
| Playlist of 13 tracks | 62 s | 14 s, with BPM and key |
| Searching YouTube Music | 1.0 to 1.2 s | 0.5 s |
| Size of the app | 219 MB | 16 MB |

The size no longer includes ffmpeg and yt-dlp, which are now separate programs.

## Fixed

- Zooming works with ⌘ or Ctrl and + or −, by pinching, and in the settings. The list no longer jumps around while downloads are running.
- Downloads no longer wait forever when the drive with your music folder is not connected; Crate tells you which drive is missing.
- Cancelling works at every moment, stops the work at once, and leaves no unfinished files behind. The same goes for quitting.
- Songs with titles in Japanese, Cyrillic and other scripts are recognised as already downloaded.
- Long playlists no longer slow the window down.
- Problems during the scan of a mix are shown instead of ignored.

## Safer

- Crate no longer runs a local web server. In v0.1.2, other programs on the same computer could use it to read your settings, including the Spotify client secret.
- Tokens, keys and cookies are encrypted, with the key in the keychain of your system.
- [SECURITY.md](https://github.com/mitchhvl/crate-desktop/blob/main/SECURITY.md) has the details, and shows how to check your download.

## Good to know

- Your settings, Spotify keys and cookies are taken over. The first time, macOS may ask whether Crate can use the keychain. If you go back to v0.1.2 later, you have to enter keys and cookies again.
- TIDAL and Spotify only talk to registered apps, so you need a Client ID of your own; the Accounts tab shows how to get one. Spotify asks for a Premium account for that.
- Syncing playlists is new, and has had less testing with real accounts than the rest of Crate. Try it with one small playlist first.
- To find songs on TIDAL, your app there needs the scope `search.read`. The Accounts tab shows what is switched on and what is missing.
- Google does not always allow signing in from a window of another app. Then a `cookies.txt` is the way to do it.
- The builds are not notarized by Apple. macOS blocks the first start; allow it in System Settings → Privacy & Security.
- Only download music you have the right to download, and respect the terms of the services you use. Crate is not affiliated with any of them.
