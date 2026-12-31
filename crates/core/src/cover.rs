//! Cover art: fetched next to the audio, checked, and shaped for the file format.

use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{Error, Result};
use crate::platform::{host_is, is_video_id};
use crate::process::{Cmd, run_lines};
use crate::transcode::INPUT_RULES;

const MAX_COVER: u64 = 10 << 20;
/// Large enough for any screen, small enough not to bloat every file.
const SIZE: u32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Jpeg,
    Png,
    Webp,
}

fn sniff(data: &[u8]) -> Option<Kind> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(Kind::Jpeg)
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(Kind::Png)
    } else if data.len() > 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        Some(Kind::Webp)
    } else {
        None
    }
}

/// Ask for a sensible size and for JPEG where the image host lets us choose. The
/// original address is the fallback.
fn better_versions(url: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(parsed) = Url::parse(url) {
        let host = parsed.host_str().unwrap_or_default();
        if host_is(host, "googleusercontent.com") || host_is(host, "ggpht.com") {
            let base = url.split_once('=').map_or(url, |(base, _)| base);
            out.push(format!("{base}=w{SIZE}-h{SIZE}-l90-rj"));
        } else if host == "i.ytimg.com" && url.contains("/vi_webp/") {
            let path = parsed.path().replace("/vi_webp/", "/vi/").replace(".webp", ".jpg");
            out.push(format!("https://i.ytimg.com{path}"));
        } else if host_is(host, "sndcdn.com") {
            for size in ["-large.", "-original."] {
                if url.contains(size) {
                    out.push(url.replace(size, "-t500x500."));
                }
            }
        }
    }
    out.push(url.to_owned());
    out
}

/// A larger or smaller version of a known image, for thumbnails in the UI.
pub fn thumbnail(url: &str) -> String {
    match Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)) {
        Some(host) if host_is(&host, "googleusercontent.com") => {
            let base = url.split_once('=').map_or(url, |(base, _)| base);
            format!("{base}=w120-h120-l90-rj")
        }
        Some(host) if host == "i.ytimg.com" => {
            // The query string makes these long and unique; the plain address works too.
            let plain = url.split_once('?').map_or(url, |(base, _)| base);
            let id = plain.split('/').nth(4).filter(|id| is_video_id(id));
            id.map_or_else(|| plain.to_owned(), |id| format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"))
        }
        Some(host) if host_is(&host, "dzcdn.net") => match url.rsplit_once('/') {
            // ".../1000x1000-000000-80-0-0.jpg"
            Some((base, size)) if size.contains('x') && size.contains('-') => {
                let rest = size.split_once('-').map_or("", |(_, rest)| rest);
                format!("{base}/120x120-{rest}")
            }
            _ => url.to_owned(),
        },
        _ => url.to_owned(),
    }
}

/// Download a cover and make it a JPEG that fits in a file. YouTube pads album art to
/// 16:9; `album_art` cuts out the square in the middle.
pub async fn fetch(
    http: &reqwest::Client,
    url: &str,
    album_art: bool,
    dir: &Path,
    ffmpeg: &Path,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    let mut last = Error::invalid("no cover");
    for candidate in better_versions(url) {
        match fetch_one(http, &candidate).await {
            Ok((data, kind)) => {
                let padded = Url::parse(&candidate).is_ok_and(|u| u.host_str() == Some("i.ytimg.com"));
                let crop = album_art && padded;
                if kind == Kind::Jpeg && !crop {
                    return Ok(data);
                }
                return convert(&data, crop, dir, ffmpeg, cancel).await;
            }
            Err(err) => last = err,
        }
    }
    Err(last)
}

async fn convert(data: &[u8], crop: bool, dir: &Path, ffmpeg: &Path, cancel: &CancellationToken) -> Result<Vec<u8>> {
    let (input, output) = (dir.join("cover.img"), dir.join("cover.jpg"));
    tokio::fs::write(&input, data).await.map_err(Error::io("could not save the cover"))?;
    let crop = if crop { r"crop=min(iw\,ih):min(iw\,ih)," } else { "" };
    let cmd = Cmd::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats", "-y"])
        .args(INPUT_RULES)
        .arg("-i")
        .arg(&input)
        .args(["-map", "0:v:0", "-frames:v", "1", "-map_metadata", "-1"])
        .args(["-vf", &format!(r"{crop}scale=min({SIZE}\,iw):-2")])
        .args(["-c:v", "mjpeg", "-q:v", "2", "-pix_fmt", "yuvj420p", "-f", "mjpeg"])
        .arg(&output)
        .cwd(dir);
    let status = run_lines(&cmd, cancel, Duration::from_secs(20), |_, _| true).await?;
    if !status.is_some_and(|s| s.success()) {
        return Err(Error::invalid("the cover could not be converted"));
    }
    tokio::fs::read(&output).await.map_err(Error::io("could not read the cover"))
}

async fn fetch_one(http: &reqwest::Client, url: &str) -> Result<(Vec<u8>, Kind)> {
    let mut parsed = Url::parse(url).map_err(|_| Error::invalid("the cover address is not valid"))?;
    // Every site Crate works with has its pictures on https as well.
    if parsed.scheme() == "http" && !cfg!(test) {
        let _ = parsed.set_scheme("https");
    }
    let mut response = http
        .get(parsed)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(Error::http("Cover art"))?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::http("Cover art"))? {
        data.extend_from_slice(&chunk);
        if data.len() as u64 > MAX_COVER {
            return Err(Error::invalid("the cover image is too large"));
        }
    }
    let kind = sniff(&data).ok_or_else(|| Error::invalid("the cover is not a usable image"))?;
    Ok((data, kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, serve};

    #[test]
    fn image_hosts_are_asked_for_a_good_size() {
        let first = |u: &str| better_versions(u).remove(0);
        assert_eq!(
            first("https://lh3.googleusercontent.com/abc=w120-h120-l90-rj"),
            "https://lh3.googleusercontent.com/abc=w1000-h1000-l90-rj"
        );
        assert_eq!(
            first("https://i.ytimg.com/vi_webp/x/maxresdefault.webp"),
            "https://i.ytimg.com/vi/x/maxresdefault.jpg"
        );
        assert_eq!(
            first("https://i1.sndcdn.com/artworks-1-large.jpg"),
            "https://i1.sndcdn.com/artworks-1-t500x500.jpg"
        );
        assert_eq!(better_versions("https://example.com/a.png"), ["https://example.com/a.png"]);
    }

    #[tokio::test]
    async fn only_real_images_are_accepted() {
        let base = serve(|r| match r.path.as_str() {
            "/ok" => Reply::bytes(b"\xff\xd8\xff\xe0rest".to_vec()),
            "/playlist" => Reply::bytes(b"#EXTM3U\nfile:///etc/passwd".to_vec()),
            _ => Reply::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let http = reqwest::Client::new();
        let (nothing, token) = (Path::new("/nothing/here"), CancellationToken::new());
        let get = async |url: &str| fetch(&http, url, true, dir.path(), nothing, &token).await;
        assert!(get(&format!("{base}/ok")).await.unwrap().ends_with(b"rest"));
        assert!(get(&format!("{base}/playlist")).await.is_err());
        assert!(get(&format!("{base}/missing")).await.is_err());
        assert!(get("file:///etc/passwd").await.is_err());
    }
}
