//! The engine without the app, for trying things out from a terminal:
//!
//! ```text
//! cargo run --release -p crate-core --example crate-cli -- get https://youtu.be/… flac
//! cargo run --release -p crate-core --example crate-cli -- get https://www.deezer.com/track/… aiff soundcloud
//! cargo run --release -p crate-core --example crate-cli -- scan https://youtu.be/… 60
//! cargo run --release -p crate-core --example crate-cli -- search youtube_music "kevin macleod"
//! cargo run --release -p crate-core --example crate-cli -- match https://www.deezer.com/playlist/… youtube_music
//! cargo run --release -p crate-core --example crate-cli -- tools
//! ```
//!
//! Set `CRATE_DATA_DIR` to keep it away from the settings of the installed app, and
//! `CRATE_LOG=debug` to see what happens.

use std::time::Duration;

use crate_core::engine::{Engine, Source};
use crate_core::logs::LogBuffer;
use crate_core::paths::AppPaths;
use crate_core::playlists::{Place, Service};
use crate_core::queue::Options;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> crate_core::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |n: usize| args.get(n).map(String::as_str).unwrap_or_default();
    let logs = LogBuffer::default();
    logs.install();
    let engine = Engine::start(AppPaths::discover()?, logs)?;
    let started = std::time::Instant::now();
    match arg(0) {
        "get" => {
            let or = |text: &str, other: &str| if text.is_empty() { other.to_owned() } else { text.to_owned() };
            let options = serde_json::json!({ "fmt": or(arg(2), "mp3"), "source": or(arg(3), "auto") });
            let options: Options =
                serde_json::from_value(options).map_err(|e| crate_core::Error::invalid(e.to_string()))?;
            engine.add_links(arg(1), &options).await?;
            while engine.is_busy() {
                for job in engine.queue.list() {
                    println!(
                        "{:6.2}s {:5.1}% {:?} {}/{} {:?}",
                        started.elapsed().as_secs_f64(),
                        job.progress,
                        job.status,
                        job.done + job.skipped + job.failed,
                        job.total,
                        job.active
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            for job in engine.queue.list() {
                println!("{}", serde_json::to_string_pretty(&job).unwrap_or_default());
                for track in engine.queue.watch(job.id)? {
                    println!("{}", serde_json::to_string(&track).unwrap_or_default());
                }
            }
        }
        "scan" => {
            engine.scanner.start(arg(1), arg(2).parse().unwrap_or(60))?;
            while engine.is_busy() {
                for scan in engine.scanner.list() {
                    println!(
                        "{:6.2}s {:5.1}% {:?} {}/{}",
                        started.elapsed().as_secs_f64(),
                        scan.progress,
                        scan.status,
                        scan.chunks_done,
                        scan.chunks_total
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            for scan in engine.scanner.list() {
                println!("{}", serde_json::to_string_pretty(&scan).unwrap_or_default());
            }
        }
        "search" => {
            let source: Source =
                serde_json::from_value(arg(1).into()).map_err(|e| crate_core::Error::invalid(e.to_string()))?;
            for hit in engine.search(source, arg(2)).await? {
                println!("{}", serde_json::to_string(&hit).unwrap_or_default());
            }
        }
        // What copying a playlist would come down to. Nothing is changed anywhere.
        "match" => {
            let to: Service =
                serde_json::from_value(arg(2).into()).map_err(|e| crate_core::Error::invalid(e.to_string()))?;
            let cancel = CancellationToken::new();
            let list = Place::parse(arg(1))?.read(&engine.core, &cancel, |_| ()).await?;
            println!("{:.2}s: {:?}, {} tracks", started.elapsed().as_secs_f64(), list.about.title, list.tracks.len());
            let mut left = list.tracks.into_iter().take(arg(3).parse().unwrap_or(usize::MAX));
            let mut looking = tokio::task::JoinSet::new();
            loop {
                while looking.len() < to.workers()
                    && let Some(track) = left.next()
                {
                    let (core, cancel) = (engine.core.clone(), cancel.clone());
                    looking.spawn(async move { (to.find(&core, &track.meta, &cancel).await, track.meta) });
                }
                let Some(Ok((found, meta))) = looking.join_next().await else { break };
                let name = format!("{} - {}", meta.artist().unwrap_or_default(), meta.title);
                match found {
                    Ok(Some(hit)) => {
                        println!("{:.2} {name} => {} - {}", hit.score, hit.artist.unwrap_or_default(), hit.title);
                    }
                    Ok(None) => println!("  -- {name}"),
                    Err(err) => println!("  !! {name}: {err}"),
                }
            }
        }
        "tools" => {
            for tool in engine.tools().await {
                println!("{}", serde_json::to_string(&tool).unwrap_or_default());
            }
        }
        _ => eprintln!(
            "usage: crate-cli get URL [FORMAT] [SOURCE] | scan URL [SECONDS] | search SOURCE QUERY | \
             match URL SERVICE [TRACKS] | tools"
        ),
    }
    println!("{:.2}s", started.elapsed().as_secs_f64());
    engine.shutdown();
    Ok(())
}
