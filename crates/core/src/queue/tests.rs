//! The queue against stand-ins for yt-dlp, ffmpeg and YouTube Music: small scripts and
//! a local server, so every situation can be produced on demand.
#![allow(clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt;

use serde_json::json;

use super::*;
use crate::core::Services;
use crate::deezer::Deezer;
use crate::innertube::InnerTube;
use crate::logs::LogBuffer;
use crate::paths::AppPaths;
use crate::testing::{Reply, serve};
use crate::tools::{Tool, Tools, Toolset};
use crate::vault::in_memory;

/// Behaves according to the video id. Notes start and end of every download, so tests
/// can tell what ran at the same time.
const YTDLP: &str = r#"#!/bin/sh
for last; do :; done
state="$STATE"
case "$last" in scsearch*)
  # Knows everything but "Unknown", and only has a preview of "Song 6".
  case "$last" in *Unknown*) exit 0;; esac
  name=${last#*:}; number=${name##* }; [ $number = 6 ] && length=30 || length=40
  echo "CRATE_ITEM {\"id\":\"$number\",\"webpage_url\":\"https://soundcloud.com/someone/$number\",\"title\":\"${name%% *} - ${name#* }\",\"uploader\":\"someone\",\"duration\":$length}"
  exit 0;;
esac
case " $* " in *" --flat-playlist "*)
  n=0; count=${last##*count=}
  # Somebody keeps adding to this one.
  case "$last" in *grow*) count=$(cat "$state/grow" 2>/dev/null || echo 2); echo $((count+1)) > "$state/grow";; esac
  while [ $n -lt $count ]; do
    n=$((n+1)); id=$(printf 'ok_%08d' $n)
    [ $n = 2 ] && [ "${last%%gone*}" != "$last" ] && title='[Private video]' || title="Band - Song $n"
    echo "CRATE_ITEM {\"id\":\"$id\",\"url\":\"https://www.youtube.com/watch?v=$id\",\"title\":\"$title\",\"playlist_title\":\"My: List\",\"playlist_count\":$count}"
  done
  exit 0;;
esac
id=${last##*v=}
while [ $# -gt 0 ]; do [ "$1" = "--output" ] && out=$(dirname "$2"); shift; done
echo "start $id" >> "$state/log"
say() { echo "$1" >&2; echo "end $id" >> "$state/log"; exit 1; }
case "$id" in
  dead*) say "ERROR: [youtube] $id: Video unavailable";;
  busy*) [ -e "$state/$id" ] || { touch "$state/$id"; say "ERROR: [youtube] $id: HTTP Error 429: Too Many Requests"; };;
  flap*) [ -e "$state/$id" ] || { touch "$state/$id"; say "ERROR: unable to download: The read operation timed out"; };;
esac
title="Title $id"; artist=Band; site=Youtube; format=251; abr=130.2
case "$id" in *3) abr=251;; esac
case "$id" in *preview*) title="Song 7"; artist=Artist; site=Soundcloud; format=hls_mp3_preview;; esac
echo "CRATE_INFO {\"id\":\"$id\",\"title\":\"$title\",\"track\":\"$title\",\"artists\":[\"$artist\"],\"duration\":10,\"acodec\":\"opus\",\"abr\":$abr,\"asr\":48000,\"extractor_key\":\"$site\",\"format_id\":\"$format\"}"
echo "CRATE_PROGRESS 50 100 NA 1000 1"
case "$id" in
  slow*) echo $$ > "$state/pid"; sleep 30;;
  *) sleep 0.15;;
esac
echo "CRATE_PROGRESS 100 100 NA 1000 0"
echo audio > "$out/audio.webm"
echo "end $id" >> "$state/log"
"#;

/// Writes everything it is asked for: the track itself, and the samples to measure.
const FFMPEG: &str = r#"#!/bin/sh
for each; do case "$each" in */out.*|*/samples.raw) echo converted > "$each";; esac; done
echo "out_time_us=10000000"
"#;

/// Knows one song, and what it says about that.
fn deezer(path: &str) -> Reply {
    let track = json!({"id": 1, "title": "Song 1", "duration": 10, "isrc": "NLA000000001", "release_date": "2021-03-04",
        "artist": {"name": "Artist"}, "album": {"id": 5, "title": "Album"}});
    Reply::json(&match path.split('?').next().unwrap() {
        "/search/track" => json!({ "data": [track] }).to_string(),
        "/track/1" => track.to_string(),
        "/album/5" => json!({"title": "Album", "label": "Label", "genres": {"data": [{"name": "Techno"}]}}).to_string(),
        _ => r#"{"error":{"code":800}}"#.to_owned(),
    })
}

/// YouTube Music has one playlist, in which a third song is not available any more.
fn playlist(id: &str) -> Reply {
    if id != "VLPLsongs" {
        return Reply::json("{}");
    }
    let text = |t: &str| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": t}]}}});
    let row = |n: u32| {
        json!({"musicResponsiveListItemRenderer": {"playlistItemData": {"videoId": format!("ok_{n:08}")},
            "flexColumns": [text(&format!("Song {n}")), text("Band"), text("Album")]}})
    };
    let gone = json!({"musicResponsiveListItemRenderer": {"flexColumns": [text("Song 3")]}});
    let title = json!({"title": {"runs": [{"text": "My Songs"}]}, "secondSubtitle": {"runs": [{"text": "3 songs"}]}});
    Reply::json(
        &json!({"musicResponsiveHeaderRenderer": title,
            "musicPlaylistShelfRenderer": {"contents": [row(1), row(2), gone]}})
        .to_string(),
    )
}

struct Rig {
    queue: Arc<Queue>,
    music: PathBuf,
    state: PathBuf,
    _dir: tempfile::TempDir,
}

async fn rig(settings: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&state).unwrap();
    let script = |name: &str, body: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, body.replace("$STATE", state.to_str().unwrap())).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let tool =
        |kind, path| Some(Tool { kind, program: "x".into(), path, version: "2099.01.01".into(), managed: false });
    let set = Toolset {
        ytdlp: tool(ToolKind::Ytdlp, script("yt-dlp", YTDLP)),
        ffmpeg: tool(ToolKind::Ffmpeg, script("ffmpeg", FFMPEG)),
        js: None,
    };
    // Finds "Artist Song N" as the song with id "ok_N"; knows nothing about "Unknown".
    let base = serve(|r| {
        if r.method == "GET" {
            return deezer(&r.path);
        }
        let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        if r.path.contains("/browse") {
            return playlist(body["browseId"].as_str().unwrap());
        }
        let query = body["query"].as_str().unwrap().to_owned();
        if query.contains("Refused") {
            return Reply::bytes(b"... may be sending automated queries ...".to_vec()).with_status(403);
        }
        let Some((artist, title)) = query.split_once(' ').filter(|_| !query.contains("Unknown")) else {
            return Reply::json("{}");
        };
        let number: u32 = title.rsplit(' ').next().unwrap().trim_end_matches('!').parse().unwrap();
        let text = |t: &str| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": t}]}}});
        Reply::json(
            &json!({"musicResponsiveListItemRenderer": {
                "playlistItemData": {"videoId": format!("ok_{number:08}")},
                "flexColumns": [text(title), text(&format!("{artist} • Album • 0:10"))]}})
            .to_string(),
        )
    })
    .await;
    let paths = AppPaths::at(&dir.path().join("app")).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(settings).unwrap();
    json["version"] = 2.into();
    json["sleep_max"] = json.get("sleep_max").cloned().unwrap_or(0.into());
    json["embed_cover"] = false.into();
    json["playlist_files"] = json.get("playlist_files").cloned().unwrap_or(false.into());
    json["download_dir"] = json.get("download_dir").cloned().unwrap_or_else(|| music.to_str().unwrap().into());
    std::fs::write(paths.settings(), json.to_string()).unwrap();
    let (http, vault) = (reqwest::Client::new(), in_memory(dir.path()));
    let services = Services {
        tube: InnerTube::at(http.clone(), &base, &base),
        deezer: Deezer::at(http.clone(), &base, &base),
        ..Services::new(&http, &vault)
    };
    let tools = Tools::fixed(dir.path().to_owned(), set);
    let (core, _) = Core::assemble(paths, LogBuffer::default(), vault, http, tools, services);
    Rig { queue: Queue::with_pause(core, Duration::from_millis(300)), music, state, _dir: dir }
}

fn video(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

impl Rig {
    fn add(&self, url: &str) -> JobId {
        self.queue.add_link(url, &Options::default()).unwrap()
    }

    fn job(&self, id: JobId) -> JobView {
        self.queue.list().into_iter().find(|j| j.id == id).unwrap()
    }

    async fn until(&self, id: JobId, what: impl Fn(&JobView) -> bool) -> JobView {
        for _ in 0..1000 {
            let job = self.job(id);
            if what(&job) {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out; the job is now {:#?}", self.job(id));
    }

    async fn done(&self, id: JobId) -> JobView {
        self.until(id, |j| j.finished_at.is_some()).await
    }

    fn files(&self) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() { walk(&path, root, out) } else { out.push(shown_path(&path, root)) }
            }
        }
        let mut out = Vec::new();
        walk(&self.music, &self.music, &mut out);
        out.sort();
        out
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.state.join("log")).unwrap_or_default()
    }

    fn started(&self) -> usize {
        self.log().matches("start ").count()
    }

    /// The largest number of downloads that ran at the same time.
    fn peak(&self) -> usize {
        let (mut now, mut peak) = (0usize, 0);
        for line in self.log().lines() {
            if line.starts_with("start") {
                now += 1
            } else {
                now = now.saturating_sub(1)
            }
            peak = peak.max(now);
        }
        peak
    }

    fn work_is_clean(&self) -> bool {
        std::fs::read_dir(self.queue.core.paths.work_dir()).unwrap().count() == 0
    }
}

fn track(title: &str) -> TrackMeta {
    TrackMeta { duration: Some(10.0), ..TrackMeta::new("Artist", title) }
}

#[tokio::test]
async fn a_single_track_from_link_to_library() {
    let rig = rig("{}").await;
    let options = Options { subfolder: Some("House/Deep".into()), ..Options::default() };
    let id = rig.queue.add_link(&video("ok_00000001"), &options).unwrap();
    let job = rig.done(id).await;
    assert_eq!((job.status, job.progress), (Status::Completed, 100.0));
    assert_eq!((job.title.as_deref(), job.owner.as_deref()), (Some("Title ok_00000001"), Some("Band")));
    assert_eq!(rig.files(), ["House_Deep/Band - Title ok_00000001.mp3"]);
    assert_eq!(job.quality.unwrap().kbps, Some(130));
    assert!(rig.work_is_clean());

    // The same song again, in any format: found in the library, nothing downloaded.
    let options = Options { format: Format::Flac, ..Options::default() };
    let again = rig.queue.add_link(&video("ok_00000001"), &options).unwrap();
    assert_eq!(rig.done(again).await.status, Status::Skipped);
    assert_eq!(rig.files().len(), 1);
}

#[tokio::test]
async fn a_playlist_runs_in_parallel_within_the_limit() {
    let rig = rig(r#"{"yt_concurrent":3}"#).await;
    let id = rig.add("https://www.youtube.com/playlist?list=PLgone&count=9");
    let job = rig.done(id).await;
    assert_eq!((job.status, job.done, job.total), (Status::Completed, 8, 8), "{job:?}");
    assert!(job.note.unwrap().contains("1 private"));
    assert_eq!(rig.peak(), 3);
    let files = rig.files();
    assert_eq!(files.len(), 8);
    assert!(files.iter().all(|f| f.starts_with("My_ List/Band - Title ok_")), "{files:?}");
}

#[tokio::test]
async fn adding_a_list_again_only_brings_in_what_is_new() {
    let rig = rig("{}").await;
    let list = |count: u32| format!("https://www.youtube.com/playlist?list=PL&count={count}");
    let job = rig.done(rig.add(&list(3))).await;
    assert_eq!((job.done, job.skipped, job.kbps), (3, 0, Some((130, 251))));

    // Two were added since. The others are recognised without asking the site about them,
    // by the page they came from: the list calls them something else.
    let job = rig.done(rig.add(&list(5))).await;
    assert_eq!((job.done, job.skipped, job.gone), (2, 3, 0), "{job:?}");
    assert_eq!(rig.started(), 5);

    // The user tidied up: one is somewhere else, one has another name.
    let folder = rig.music.join("My_ List");
    std::fs::rename(folder.join("Band - Title ok_00000001.mp3"), rig.state.join("elsewhere.mp3")).unwrap();
    std::fs::rename(folder.join("Band - Title ok_00000002.mp3"), folder.join("128 Great.mp3")).unwrap();
    let id = rig.add(&list(5));
    let job = rig.done(id).await;
    assert_eq!((job.status, job.done, job.skipped, job.gone), (Status::Skipped, 0, 5, 2), "{job:?}");
    let tracks = rig.queue.watch(id).unwrap();
    assert!(tracks[0].gone && tracks[0].file.is_none() && !tracks[2].gone && tracks[2].file.is_some());
    assert_eq!(rig.started(), 5);

    // Unless that is not what they want.
    rig.queue.download_again(id).unwrap();
    let job = rig.done(id).await;
    assert_eq!((job.status, job.done, job.skipped, job.gone), (Status::Completed, 2, 3, 0), "{job:?}");
    assert_eq!(rig.started(), 7);

    // Asking for one track means wanting it.
    std::fs::remove_file(folder.join("Band - Title ok_00000005.mp3")).unwrap();
    assert_eq!(rig.done(rig.add(&video("ok_00000005"))).await.status, Status::Completed);
    // Another folder starts empty.
    let elsewhere = rig.state.join("usb").to_str().unwrap().to_owned();
    let patch = json!({ "download_dir": elsewhere }).to_string();
    rig.queue.core.settings.update(serde_json::from_str(&patch).unwrap()).unwrap();
    let job = rig.done(rig.add(&list(2))).await;
    assert_eq!((job.done, job.skipped), (2, 0), "{job:?}");
}

#[tokio::test]
async fn a_finished_list_can_be_checked_for_new_tracks() {
    let rig = rig("{}").await;
    let id = rig.add("https://www.youtube.com/playlist?list=PLgrow");
    assert_eq!(rig.done(id).await.done, 2);
    rig.queue.look_for_new(id).unwrap();
    assert!(rig.queue.look_for_new(id).is_err(), "one at a time");
    let job = rig.done(id).await;
    assert_eq!((job.done, job.skipped, job.total), (1, 2, 3), "{job:?}");
    assert_eq!(rig.started(), 3);
}

#[tokio::test]
async fn every_list_gets_a_playlist_file() {
    let rig = rig(r#"{"playlist_files":true}"#).await;
    let tracks = vec![track("Song 5"), track("Unknown Thing"), track("Song 4")];
    let id = rig.queue.add_tracks("My: set", tracks, &Options::default()).unwrap();
    let job = rig.until(id, |j| j.playlist_file.is_some()).await;
    assert_eq!(job.playlist_file.as_deref(), Some("My_ set.m3u8"));
    let file = rig.queue.playlist_file(id).unwrap();
    assert_eq!(file, rig.music.join("Playlists/My_ set.m3u8"));
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        text,
        "#EXTM3U\n#EXTINF:10,Artist - Song 5\n../Artist - Song 5.mp3\n\
         #EXTINF:10,Artist - Song 4\n../Artist - Song 4.mp3\n"
    );
    // Trying the rest again does not make a second one.
    rig.queue.retry(id, None).unwrap();
    rig.done(id).await;

    let id = rig.add("https://music.youtube.com/playlist?list=PLsongs");
    let job = rig.until(id, |j| j.playlist_file.is_some()).await;
    assert_eq!(job.playlist_file.as_deref(), Some("My Songs.m3u8"));
    let text = std::fs::read_to_string(rig.queue.playlist_file(id).unwrap()).unwrap();
    assert!(text.contains("\n../My Songs/Band - Title ok_00000001.mp3\n"), "{text}");
    // Somewhere else the same recording goes by another name.
    let id = rig.queue.add_tracks("Other", vec![track("Song 1")], &Options::default()).unwrap();
    assert_eq!(rig.until(id, |j| j.playlist_file.is_some()).await.skipped, 1);
    let text = std::fs::read_to_string(rig.queue.playlist_file(id).unwrap()).unwrap();
    assert_eq!(text, "#EXTM3U\n#EXTINF:10,Artist - Song 1\n../My Songs/Band - Title ok_00000001.mp3\n");
    // One track is not a list.
    let single = rig.add(&video("ok_00000009"));
    rig.done(single).await;
    assert!(rig.queue.playlist_file(single).is_err());
    assert_eq!(rig.files().iter().filter(|f| f.ends_with(".m3u8")).count(), 3, "{:?}", rig.files());
}

#[tokio::test]
async fn the_user_hears_that_a_sign_in_has_ended() {
    let rig = rig("{}").await;
    let line = |name: &str| format!(".youtube.com\tTRUE\t/\tTRUE\t4000000000\t{name}\tx\n");
    let cookies = &rig.queue.core.cookies;
    cookies.add(None, "", &(line("LOGIN_INFO") + &line("SAPISID"))).await.unwrap();
    cookies.mark_signed_out(Platform::Youtube).unwrap();
    let job = rig.done(rig.add("https://www.youtube.com/playlist?list=PL&count=2")).await;
    assert_eq!((job.done, job.signed_in), (2, false));
    assert!(job.note.unwrap().starts_with("YouTube does not accept your sign-in any more"));
}

#[tokio::test]
async fn youtube_music_is_asked_for_its_own_playlists() {
    let rig = rig("{}").await;
    let job = rig.done(rig.add("https://music.youtube.com/playlist?list=PLsongs")).await;
    assert_eq!((job.status, job.done, job.total), (Status::Completed, 2, 2), "{job:?}");
    assert_eq!((job.title.as_deref(), job.note.unwrap().starts_with("1 private")), (Some("My Songs"), true));
    assert!(rig.files().iter().all(|f| f.starts_with("My Songs/Band - Title ok_")), "{:?}", rig.files());
    // What it does not want to show goes the long way around.
    let job = rig.done(rig.add("https://music.youtube.com/playlist?list=PLother&count=3")).await;
    assert_eq!((job.status, job.title.as_deref(), job.total), (Status::Completed, Some("My: List"), 3), "{job:?}");
}

#[tokio::test]
async fn downloads_go_on_while_searching_is_refused() {
    let rig = rig("{}").await;
    let options = Options { source: Some(AudioSource::YoutubeMusic), ..Options::default() };
    let named = rig.queue.add_tracks("Set", vec![track("Refused 1"), track("Song 2")], &options).unwrap();
    let job = rig.until(named, |j| j.done == 1 && j.note.is_some()).await;
    assert_eq!((job.failed, job.finished_at), (0, None), "{job:?}");
    assert_eq!(
        job.note.as_deref(),
        Some("The site is limiting searches. Crate continues by itself in about 10 minutes.")
    );
    let link = rig.add(&video("ok_00000001"));
    assert_eq!(rig.done(link).await.status, Status::Completed);
}

#[tokio::test]
async fn a_later_song_does_not_wait_for_a_long_playlist() {
    let rig = rig(r#"{"yt_concurrent":1}"#).await;
    let list = rig.add("https://www.youtube.com/playlist?list=PL&count=12");
    rig.until(list, |j| j.done >= 1).await;
    let single = rig.add(&video("ok_00000099"));
    rig.done(single).await;
    let list = rig.job(list);
    assert!(list.finished_at.is_none() && list.done < 6, "{} of the list were done first", list.done);
    rig.queue.shutdown();
}

#[tokio::test]
async fn cancelling_is_immediate_and_leaves_nothing_behind() {
    let rig = rig(r#"{"yt_concurrent":1}"#).await;
    let running = rig.add(&video("slow0000001"));
    let waiting = rig.add(&video("ok_00000001"));
    rig.until(running, |j| j.progress > 0.0).await;
    assert_eq!(rig.job(waiting).status, Status::Queued);
    rig.queue.cancel(waiting).unwrap();
    assert_eq!(rig.job(waiting).status, Status::Cancelled, "a queued job is cancelled right away");
    rig.queue.cancel(running).unwrap();
    assert_eq!(rig.job(running).status, Status::Cancelled);
    // The slot is free again, and the process is really gone.
    let next = rig.add(&video("ok_00000002"));
    assert_eq!(rig.done(next).await.status, Status::Completed);
    let pid = std::fs::read_to_string(rig.state.join("pid")).unwrap();
    let alive = std::process::Command::new("/bin/kill").args(["-0", pid.trim()]).output().unwrap();
    assert!(!alive.status.success());
    assert_eq!(rig.files().len(), 1);
    assert!(rig.work_is_clean());
    // A cancelled job can be started again.
    rig.queue.retry(waiting, None).unwrap();
    assert_eq!(rig.done(waiting).await.status, Status::Completed);
}

#[tokio::test]
async fn hiccups_are_retried_and_real_errors_are_not() {
    let rig = rig("{}").await;
    let flap = rig.add(&video("flap0000001"));
    let dead = rig.add(&video("dead0000001"));
    let job = rig.done(dead).await;
    assert_eq!(job.status, Status::Failed);
    assert_eq!(job.error.as_deref(), Some("No longer available on the site."));
    assert!(job.error_log.unwrap().contains("Video unavailable"));
    assert_eq!(rig.log().matches("start dead").count(), 1);
    assert_eq!(rig.done(flap).await.status, Status::Completed);
    assert_eq!(rig.log().matches("start flap").count(), 2);
}

#[tokio::test]
async fn a_rate_limit_pauses_everything_that_uses_youtube() {
    let rig = rig(r#"{"yt_concurrent":1}"#).await;
    let limited = rig.add(&video("busy0000001"));
    let other = rig.add(&video("ok_00000001"));
    let started = Instant::now();
    assert_eq!(rig.done(limited).await.status, Status::Completed);
    assert_eq!(rig.done(other).await.status, Status::Completed);
    assert!(started.elapsed() >= Duration::from_millis(300));
    let log = rig.log();
    let order: Vec<_> = log.lines().filter(|l| l.starts_with("start")).collect();
    assert_eq!(order[0], "start busy0000001");
    assert_eq!(order.len(), 3);
}

#[tokio::test]
async fn catalogue_tracks_are_matched_and_doubles_skipped() {
    let rig = rig("{}").await;
    let tracks = vec![track("Song 1"), track("Song 2"), track("song 1!"), track("Unknown Thing")];
    let id = rig.queue.add_tracks("My set", tracks, &Options::default()).unwrap();
    let job = rig.done(id).await;
    assert_eq!((job.done, job.skipped, job.failed), (2, 1, 1), "{job:?}");
    // Named after the catalogue, not after the video.
    assert_eq!(rig.files(), ["Artist - Song 1.mp3", "Artist - Song 2.mp3"]);
    let tracks = rig.queue.watch(id).unwrap();
    assert!(tracks[3].error.as_ref().unwrap().contains("No reliable match"));
    assert_eq!(tracks[0].matched.as_deref(), Some("Artist - Song 1"));
    // Completed with what Deezer knows, but only for the song it is about.
    let about = |index: usize| rig.queue.lock().jobs[&id].tracks[index].meta.clone().unwrap();
    let first = about(0);
    assert_eq!((first.label.as_deref(), first.genre.as_deref()), (Some("Label"), Some("Techno")));
    assert_eq!((first.date.as_deref(), first.isrc.as_deref()), (Some("2021-03-04"), Some("NLA000000001")));
    assert_eq!(about(1).label, None);

    // Retrying touches only what failed.
    let before = rig.log().lines().count();
    rig.queue.retry(id, None).unwrap();
    let job = rig.done(id).await;
    assert_eq!((job.done, job.failed), (2, 1));
    assert_eq!(rig.log().lines().count(), before);
}

#[tokio::test]
async fn the_chosen_source_is_the_one_that_is_used() {
    let rig = rig("{}").await;
    let long = |title: &str| TrackMeta { duration: Some(40.0), ..TrackMeta::new("Artist", title) };
    let from = |source| Options { source: Some(source), ..Options::default() };
    let tracks = vec![long("Song 5"), long("Song 6")];
    let id = rig.queue.add_tracks("My set", tracks, &from(AudioSource::Soundcloud)).unwrap();
    let job = rig.done(id).await;
    assert_eq!((job.platform, job.source), (Platform::Soundcloud, Some(AudioSource::Soundcloud)));
    // One of them is only there as a preview, which is not a match.
    assert_eq!((job.done, job.failed, job.elsewhere), (1, 1, 1), "{job:?}");
    assert!(rig.log().contains("start https://soundcloud.com/someone/5") && !rig.log().contains("someone/6"));
    assert!(rig.queue.watch(id).unwrap()[1].error.as_ref().unwrap().contains("on SoundCloud"));

    rig.queue.retry(id, Some(AudioSource::Auto)).unwrap();
    let job = rig.done(id).await;
    assert_eq!((job.done, job.elsewhere), (2, 0), "{job:?}");
    assert!(rig.log().contains("start ok_00000006"));
}

#[tokio::test]
async fn a_preview_is_not_saved_as_the_track() {
    let rig = rig("{}").await;
    let id = rig.add("https://soundcloud.com/someone/preview");
    let job = rig.done(id).await;
    assert_eq!((job.status, job.elsewhere, job.source), (Status::Failed, 1, None));
    assert!(job.error.unwrap().contains("30 seconds") && rig.files().is_empty());
    // By now its name is known, so it can be found somewhere else.
    rig.queue.retry(id, Some(AudioSource::YoutubeMusic)).unwrap();
    let job = rig.done(id).await;
    assert_eq!((job.status, job.source), (Status::Completed, Some(AudioSource::YoutubeMusic)));
    assert_eq!(rig.files(), ["Artist - Song 7.mp3"]);
}

#[tokio::test]
async fn an_unusable_download_folder_is_reported_at_once() {
    let rig = rig(r#"{"download_dir":"/Volumes/crate-test-missing/x"}"#).await;
    if cfg!(target_os = "macos") {
        let id = rig.add(&video("ok_00000001"));
        let job = rig.done(id).await;
        assert_eq!(job.status, Status::Failed);
        assert!(job.error.unwrap().contains("not connected"));
        assert_eq!(rig.log(), "");
    }
}

#[tokio::test]
async fn updates_only_contain_what_changed() {
    let rig = rig(r#"{"yt_concurrent":2}"#).await;
    let list = rig.add("https://www.youtube.com/playlist?list=PL&count=12");
    rig.until(list, |j| j.total == 12 && !j.looking_up).await;
    assert_eq!(rig.queue.watch(list).unwrap().len(), 12);
    rig.queue.take_changes();
    let (mut seen, mut largest) = (BTreeSet::new(), 0);
    while rig.job(list).finished_at.is_none() {
        if let Some(changes) = rig.queue.take_changes() {
            for (id, tracks) in changes.tracks {
                assert_eq!(id, list);
                largest = largest.max(tracks.len());
                seen.extend(tracks.iter().map(|t| t.index));
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Two at a time, so at most two that just ended and the two that took their place.
    assert!(seen.len() >= 8 && (1..=4).contains(&largest), "{} tracks, {largest} at once", seen.len());
    rig.queue.take_changes();
    assert!(rig.queue.take_changes().is_none(), "nothing changed, nothing sent");

    // Tracks are only sent while the list is open.
    rig.queue.unwatch(list);
    rig.queue.touch_all(list);
    assert!(rig.queue.take_changes().unwrap().tracks.is_empty());
    rig.queue.clear_finished();
    assert_eq!(rig.queue.take_changes().unwrap().removed, [list]);
    assert!(rig.queue.list().is_empty());
}

#[tokio::test]
async fn bad_requests_are_refused_up_front() {
    let rig = rig("{}").await;
    let add = |url: &str| rig.queue.add_link(url, &Options::default());
    assert!(add("--exec=rm").is_err());
    assert!(add("https://open.spotify.com/episode/37i9dQZF1DXcBWIGoYBM5M").is_err());
    assert!(add("https://tidal.com/browse/track/1").unwrap_err().to_string().contains("Link your TIDAL account"));
    assert!(rig.queue.add_tracks("x", vec![], &Options::default()).is_err());
    let long = Options { subfolder: Some("x".repeat(300)), ..Options::default() };
    assert!(rig.queue.add_link(&video("ok_00000001"), &long).is_err());
    assert!(rig.queue.list().is_empty());
    assert!(rig.queue.cancel(99).is_err() && rig.queue.retry(99, None).is_err());
}
