# Crate

A music downloader for DJs. Paste a link, get audio files with cover art, BPM, key and everything else you sort by, in the format you want. Give it a mix and it finds out which tracks are in it. And it keeps your playlists the same on every service you use.

Crate is a desktop app for macOS, Windows and Linux, written in Rust. It is small, starts in a fraction of a second, and keeps your accounts encrypted on your own computer.

## Where it gets music

| Source | Links | Search | The audio comes from |
|---|---|---|---|
| YouTube Music | tracks, albums, playlists | yes | YouTube Music |
| YouTube | videos, playlists | yes | YouTube |
| SoundCloud | tracks, sets, likes | yes | SoundCloud |
| Bandcamp | tracks, albums | no | Bandcamp |
| Deezer | tracks, albums, playlists | yes | the source you choose |
| Spotify | tracks, albums, playlists | with your account | the source you choose |
| TIDAL | tracks, albums, playlists, liked tracks | with your account | the source you choose |

**TIDAL, Spotify and Deezer do not let other apps download their music, and Crate does not work around that.** It reads the track list and looks for the same recordings elsewhere, comparing artist, title, version and length. A track without a good match is reported as not found, instead of being replaced by whatever comes closest.

Once you are signed in, the search bar also looks through your own playlists, by name and by what is in them. The first time, Crate has to read them all; after that it only looks at what has changed. On SoundCloud it looks at the names, and at the tracks if you ask for it, because that takes a while.

### Choosing the source

The first time you download something from TIDAL, Spotify, Deezer or a DJ set, Crate asks where the audio should come from, and shows how good each source is with the accounts you have connected. Tick *Always use this source* and it does not ask again. You can change it in the settings, or for one download only.

| Source | Without an account | With an account |
|---|---|---|
| YouTube Music | up to 160 kbps Opus | 256 kbps with YouTube Premium |
| YouTube | up to 160 kbps Opus | the same |
| SoundCloud | up to 160 kbps AAC | the original file, often WAV, where the artist offers it as a download; 256 kbps with Go+ |
| Best match | YouTube Music first, then YouTube, then SoundCloud | |

## What you get

Formats: MP3, M4A (AAC), OPUS, FLAC, WAV and AIFF. Most sites send compressed audio. Saving that as FLAC, WAV or AIFF keeps every bit of it, but does not turn it into lossless music.

Every file has its title, artists, remixer, album, label, genre, year, ISRC and cover art where those are known, and its **BPM and key**, in the fields where DJ software looks for them.

Crate measures BPM and key from the music itself, because what services say about them is often missing and sometimes wrong. That takes about a tenth of a second per track. On test tracks with a known tempo it is never more than 0.02 BPM off. Music that was not made to a click has no exact tempo, and gets the average. Nothing can hear for sure whether a track is 87 or 174 BPM, so keep an eye on those, just as with any DJ software.

### Only what is new

Add a playlist again and Crate only downloads the tracks that were not there before. It remembers what it downloaded, so this also works after you renamed files or moved them to another folder. Tracks with the same artist and title count as one. On a finished list, *Look for new* does the same. If you do want everything once more, for example because you now have YouTube Premium, move the old files out of the folder and add the list again: Crate then offers to download those tracks once more.

### In rekordbox and other DJ software

With every list, Crate saves a playlist file in the folder *Playlists*. In rekordbox, choose *File › Import › Import Playlist* and pick that file: all tracks come in at once and in the right order. You can switch this off in the settings.

rekordbox plays the AIFF files of Crate as they are: plain AIFF, 16 or 24 bits, at a sample rate it knows. If it shows a red mark next to a track and *Unknown* as its file type, then another program put that track straight into rekordbox's database. Remove it from the collection, and import the file through rekordbox itself.

## Playlists on several services

Under *Playlists* you bring playlists from one service to another, between Spotify, TIDAL, Deezer, YouTube Music and SoundCloud, in one direction or both.

**All of them.** Choose a service and where your playlists should go. Crate shows what it is going to do with each: make a new playlist, or add to the one with the same name. Tracks it is sure about are added right away. The ones it doubts are in one list, for you to decide about. From then on, *Sync all* brings over what is new, including the playlists you made in the meantime. Crate first asks the services what has changed and leaves the rest alone, so that is a matter of seconds.

**Just one**, also of somebody else, or your liked songs. Crate looks up every track and shows what it found. Nothing changes until you agree.

- You need to be signed in at the service you copy to. To copy one playlist from Spotify, Deezer, YouTube Music or SoundCloud, a public link is enough.
- Crate only adds tracks. It never removes any, and does not bring back what you removed yourself.
- It syncs when you ask for it, never by itself.
- YouTube Music and SoundCloud do not say which playlists have changed, so those are read every time.
- On SoundCloud, Crate only adds to playlists it made itself. Adding there means sending the whole list again, and Crate does not take that risk with yours.
- YouTube turns away programs that search too fast, so looking up many tracks there goes at about one per second.

## Install

Get the latest version from the [releases page](https://github.com/mitchhvl/crate-desktop/releases): a `.dmg` for macOS, an installer for Windows, a `.deb` or `.AppImage` for Linux.

The builds are not signed with a paid developer certificate, so your system warns you the first time:

- **macOS**: open Crate once, then go to System Settings → Privacy & Security and choose *Open Anyway*.
- **Windows**: choose *More info* → *Run anyway*.

Each release comes with checksums and a proof of origin; [SECURITY.md](SECURITY.md#checking-a-download) explains how to check them.

### What Crate needs

Crate uses three programs: [yt-dlp](https://github.com/yt-dlp/yt-dlp) to fetch audio, [ffmpeg](https://ffmpeg.org) to convert it, and, for YouTube, a JavaScript runtime such as [Deno](https://deno.com) or Node. If you already have them, Crate finds them. If not, it offers to install them with one click.

Sites change all the time. When YouTube downloads suddenly stop working, the cure is nearly always a newer yt-dlp: see Settings → Tools, or `brew upgrade yt-dlp` if you installed it with Homebrew.

## Accounts

Crate works without accounts. This is what you gain by adding them, under the *Accounts* tab. Press *Sign in*, sign in on the page of the service, and Crate notices by itself when you are done. A green dot means that you are signed in, a red one that you are not, or that the service does not accept your sign-in any more.

### TIDAL

Search TIDAL, browse and queue your own playlists, albums and liked tracks, and copy playlists. TIDAL only talks to registered apps, and Crate does not come with a registration, so you use one of your own. That is free:

1. Create an app in the [TIDAL developer dashboard](https://developer.tidal.com/dashboard).
2. Add `http://127.0.0.1:8765/callback` as redirect address, exactly like that.
3. Switch on the scopes `playlists.read`, `playlists.write` and `collection.read`. To search TIDAL, and to copy playlists *to* TIDAL, you need `search.read` as well: without it, TIDAL does not let Crate find songs. Save, and tell Crate which ones you switched on.
4. Paste the Client ID into Crate and press *Sign in with TIDAL*. Crate never asks for your password or a client secret: you sign in on TIDAL's own page.

If TIDAL's page says that something went wrong, the number next to it tells what to do:

- **1002**: Crate asks for a scope that is not switched on for your app. Switch it on in the dashboard and save, or press *Error 1002: ask for less* in Crate and do without. You can always *Ask TIDAL again* later.
- **1005 or 11102**: the Client ID or the redirect address is not the same as in the dashboard. A single extra `/` is enough to go wrong.
- Some new apps are refused even when everything is right. Only TIDAL can solve that, and [their forum](https://github.com/orgs/tidal-music/discussions) is the place to ask.

Your developer app is bound by [TIDAL's developer terms](https://developer.tidal.com/documentation/guidelines/guidelines-developer-terms). They restrict, among other things, combining TIDAL with other services, copying playlists from there, and commercial use. Read them and decide for yourself whether your use fits.

### Spotify

Links work without an account. Sign in to search Spotify, to use your own playlists and liked songs, to read playlists of more than 100 tracks, and to copy playlists. As with TIDAL, you use an app of your own:

1. Create an app in the [Spotify developer dashboard](https://developer.spotify.com/dashboard). Spotify only allows this [with a Premium account](https://developer.spotify.com/personal/documentation/web-api/concepts/access-tiers.md).
2. Add `http://127.0.0.1:8000/` as redirect address, and choose *Web API*.
3. Paste the Client ID into Crate and press *Sign in with Spotify*.

### YouTube, SoundCloud, Deezer and Bandcamp

These have no official way to sign in for an app like Crate, so it opens a window with the site's own page. As soon as you are signed in there, Crate keeps the cookies of that site, encrypted, and closes the window.

- **YouTube**: better sound with Premium, which Crate recognises by itself, fewer interruptions, and your own playlists on YouTube Music.
- **SoundCloud**: original files, better sound with Go+, and your own playlists.
- **Deezer**: your own playlists, albums and favourite tracks.
- **Bandcamp**: pages that are not open to everyone.

Google in particular does not always allow signing in from a window like this. Then sign in with your own browser, export a `cookies.txt`, and add it under *Use a cookies.txt file instead*. Such a file gives access to your account: treat it like a password, and delete it once you have added it.

## Where Crate keeps things

| | macOS | Windows | Linux |
|---|---|---|---|
| Settings, accounts | `~/Library/Application Support/Crate` | `%LOCALAPPDATA%\Crate\Crate` | `~/.local/share/Crate` |
| Temporary files | `~/Library/Caches/Crate` | `%LOCALAPPDATA%\Crate\Crate\cache` | `~/.cache/Crate` |
| Music | `~/Downloads/Crate`, or the folder you choose | the same | the same |

Tokens, keys and cookies are encrypted. The key to them is in the macOS keychain, Windows Credential Manager or your Linux desktop's keyring. [SECURITY.md](SECURITY.md#what-crate-remembers) lists what else Crate remembers.

## Development

You need [Rust](https://rustup.rs) 1.95 or newer; if you use rustup, it fetches the exact version by itself. There is no Node, no bundler and no build step for the interface. Linux also needs a few system libraries:

```bash
sudo apt install libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev libssl-dev
```

Start the app:

```bash
cargo run -p crate-desktop
```

Set `CRATE_DATA_DIR` to a folder of your choice to keep a test copy away from your real settings, and `CRATE_LOG=debug` to see what it is doing.

| Command | What it does |
|---|---|
| `cargo test --workspace` | all tests; none of them use the internet |
| `cargo test -p crate-desktop --test window` | opens the real window and checks that page and engine understand each other |
| `cargo clippy --workspace --all-targets` | lints |
| `cargo deny check` | known vulnerabilities and licences of all libraries |
| `cargo run --release -p crate-core --example crate-cli` | the engine without the app, from the terminal |

To build an installer, install Tauri's command line tool once and run it from the project folder. The result ends up in `target/release/bundle`.

```bash
cargo install tauri-cli --version 2.13.1 --locked
```

```bash
cargo tauri build
```

What you build yourself contains names of folders on your computer, and with that your user name. To share Crate with others, use the files that GitHub builds (see [Releasing](#releasing)).

### How it fits together

```
crates/core/        the engine; knows nothing about windows
  src/engine.rs       what the app can ask of it, and the updates it sends back
  src/queue/          jobs, parallel downloads, retries, cancelling
  src/playlists/      keeping playlists the same on several services, and searching in them
  src/history.rs      what was downloaded before
  src/source.rs       where the audio can come from, and how good it is there
  src/ytdlp.rs        fetching audio
  src/transcode.rs    converting it
  src/analysis/       measuring BPM and key
  src/tags.rs         writing everything that is known into the file
  src/matcher.rs      is this the same recording?
  src/innertube.rs    searching YouTube and YouTube Music
  src/tidal/          TIDAL; next to it are spotify.rs, deezer.rs, ytmusic.rs and soundcloud.rs
  src/oauth/          signing in through your own browser, for TIDAL and Spotify
  src/cookies.rs      signing in to the other sites
  src/scan.rs         taking a mix apart
  src/shazam/         audio fingerprints and recognition
  src/vault.rs        encrypted storage for tokens, keys and cookies
  src/tools.rs        finding and installing yt-dlp, ffmpeg and Deno
src-tauri/          the desktop app: windows, tray, and the list of allowed commands
ui/                 the interface: plain HTML, CSS and JavaScript
```

The interface talks to the engine over Tauri's internal channel. There is no local web server and no open port, except for the few moments in which the sign-in page of TIDAL or Spotify has to find its way back.

### Releasing

Set the version in `Cargo.toml`, describe it in `RELEASE_NOTES.md`, and push a tag with the same number:

```bash
git tag v0.4.0 && git push origin v0.4.0
```

GitHub builds and tests everything and prepares a draft release. Nothing is public until you publish that draft.

## Good to know

Only download music you have the right to download, and respect the terms of the services you use. Crate is not affiliated with TIDAL, Spotify, Deezer, YouTube, SoundCloud, Bandcamp or Shazam.

Crate is available under the [MIT License](LICENSE). It builds on the work of others, see [THIRD_PARTY.md](THIRD_PARTY.md).
