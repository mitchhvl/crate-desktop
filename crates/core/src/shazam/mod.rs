//! Recognising music with Shazam. Only a fingerprint of the sound is sent, never the
//! sound itself, and nothing about the user.

pub mod fingerprint;

use std::collections::VecDeque;
use std::time::Duration;

use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::error::{Error, Result};
use crate::http::json_once;
use crate::util::{backoff, now_ms, uuid_v4};
use fingerprint::Fingerprint;

const SERVICE: &str = "Shazam";
/// Shazam answers about twenty requests per minute. We stay below that.
const PER_WINDOW: usize = 16;
const WINDOW: Duration = Duration::from_secs(60);
/// How long an answer usually takes.
const ANSWER: Duration = Duration::from_millis(400);
/// Refusals in a row before giving up; by then minutes have passed.
const PATIENCE: u32 = 5;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Song {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub year: Option<String>,
    pub isrc: Option<String>,
    pub cover: Option<String>,
}

pub struct Shazam {
    http: Client,
    base: String,
    pace: Mutex<Pace>,
}

/// The budget all requests share, so we stay below Shazam's limit instead of running
/// into it. Whoever holds the lock is the one asking.
struct Pace {
    /// When the requests of the last minute were sent.
    sent: VecDeque<Instant>,
    window: Duration,
    paused_until: Instant,
    refusals: u32,
    /// First pause after a refusal.
    pause: Duration,
}

impl Pace {
    /// When the next request may go, if it is wanted at `from`.
    fn turn(&mut self, from: Instant) -> Instant {
        while self.sent.front().is_some_and(|sent| *sent + self.window <= from) {
            self.sent.pop_front();
        }
        let full = self.sent.len() >= PER_WINDOW;
        self.sent.front().filter(|_| full).map_or(from, |first| *first + self.window).max(self.paused_until)
    }

    async fn wait_for_turn(&mut self) {
        let turn = self.turn(Instant::now());
        tokio::time::sleep_until(turn).await;
        self.turn(turn);
        self.sent.push_back(Instant::now());
    }

    fn turned_away(&mut self, retry_after: Option<Duration>) {
        let pause = retry_after.unwrap_or(self.pause * (1 << self.refusals.min(2)));
        self.refusals += 1;
        tracing::info!("Shazam asks for a break of {} seconds", pause.as_secs());
        self.paused_until = Instant::now() + pause;
    }

    /// About how long a number of requests will take.
    fn time_for(&self, requests: usize) -> Duration {
        let began = Instant::now();
        let mut plan = Self { sent: self.sent.clone(), ..*self };
        let mut at = began;
        for _ in 0..requests {
            at = plan.turn(at);
            plan.turn(at);
            plan.sent.push_back(at);
            at += ANSWER;
        }
        at - began
    }
}

impl Shazam {
    pub fn new(http: Client) -> Self {
        Self::at(http, "https://amp.shazam.com")
    }

    pub fn at(http: Client, base: &str) -> Self {
        let pace = Pace {
            sent: VecDeque::new(),
            window: WINDOW,
            paused_until: Instant::now(),
            refusals: 0,
            pause: Duration::from_secs(20),
        };
        Self { http, base: base.into(), pace: Mutex::new(pace) }
    }

    /// About how long this many requests will take from now.
    pub async fn time_for(&self, requests: usize) -> Duration {
        self.pace.lock().await.time_for(requests)
    }

    pub async fn recognize(&self, print: &Fingerprint) -> Result<Option<Song>> {
        if print.is_empty() {
            return Ok(None);
        }
        let body = json!({
            "timezone": "Europe/London",
            "signature": { "uri": print.uri(), "samplems": print.millis() },
            "timestamp": now_ms(),
            "context": {},
            "geolocation": {},
        });
        // Random for every request, so requests cannot be tied together.
        let url = format!(
            "{}/discovery/v5/en-US/GB/iphone/-/tag/{}/{}?sync=true&webv3=true&sampling=true&connected=\
             &shazamapiversion=v3&sharehub=true&hubv5minorversion=v5.1&hidelb=true&video=v3",
            self.base,
            uuid_v4(),
            uuid_v4()
        );
        let request = || {
            self.http
                .post(&url)
                .header("X-Shazam-Platform", "IPHONE")
                .header("X-Shazam-AppVersion", "14.1.0")
                .header("Accept", "*/*")
                .header("Accept-Language", "en-US")
                .json(&body)
        };
        let mut pace = self.pace.lock().await;
        let mut tries = 0;
        loop {
            pace.wait_for_turn().await;
            tries += 1;
            match json_once::<Value>(SERVICE, request()).await {
                Ok(answer) => {
                    pace.refusals = 0;
                    return Ok(song(&answer));
                }
                Err(Error::RateLimited { retry_after, .. }) if pace.refusals < PATIENCE => {
                    pace.turned_away(retry_after);
                }
                Err(err @ Error::Http { .. }) if err.is_transient() && tries < 4 => {
                    tokio::time::sleep(backoff(tries - 1, Duration::from_secs(10))).await;
                }
                Err(err) => {
                    pace.refusals = 0;
                    return Err(err);
                }
            }
        }
    }
}

fn song(answer: &Value) -> Option<Song> {
    let track = answer.get("track")?;
    let text = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let details = track["sections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["metadata"].as_array())
        .flatten()
        .collect::<Vec<_>>();
    let detail = |name: &str| details.iter().find(|d| d["title"] == name).and_then(|d| text(&d["text"]));
    Some(Song {
        title: text(&track["title"])?,
        artist: text(&track["subtitle"]).unwrap_or_default(),
        album: detail("Album"),
        year: detail("Released").filter(|y| y.len() == 4 && y.bytes().all(|b| b.is_ascii_digit())),
        isrc: text(&track["isrc"]),
        cover: text(&track["images"]["coverart"]).filter(|u| u.starts_with("https://")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, serve};

    #[tokio::test]
    async fn being_turned_away_costs_time_but_no_results() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let base = serve(move |_| match count.fetch_add(1, Ordering::SeqCst) {
            0..3 => Reply::status(429),
            _ => Reply::json(r#"{"track":{"title":"T","subtitle":"A"}}"#),
        })
        .await;
        let mut shazam = Shazam::at(Client::new(), &base);
        shazam.pace.get_mut().pause = Duration::from_millis(10);
        let shazam = Arc::new(shazam);
        let print = Arc::new(Fingerprint::of(&fingerprint::tests::signal(3)));
        let mut running = tokio::task::JoinSet::new();
        for _ in 0..3 {
            let (shazam, print) = (shazam.clone(), print.clone());
            running.spawn(async move { shazam.recognize(&print).await });
        }
        while let Some(result) = running.join_next().await {
            assert_eq!(result.unwrap().unwrap().unwrap().title, "T");
        }
        // Everyone waits together: three refusals, not three for each request.
        assert_eq!(calls.load(Ordering::SeqCst), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn never_more_than_the_budget_per_minute() {
        let shazam = Shazam::at(Client::new(), "http://127.0.0.1:1");
        assert_eq!(shazam.time_for(16).await, ANSWER * 16);
        assert_eq!(shazam.time_for(20).await, WINDOW + ANSWER * 4);
        assert_eq!(shazam.time_for(40).await, WINDOW * 2 + ANSWER * 8);
        let mut pace = shazam.pace.lock().await;
        let began = Instant::now();
        let mut sent = Vec::new();
        for _ in 0..40 {
            pace.wait_for_turn().await;
            sent.push(began.elapsed());
            tokio::time::advance(ANSWER).await;
        }
        assert!(sent[15] < Duration::from_secs(7) && sent[39] < Duration::from_secs(125));
        for (first, later) in sent.iter().zip(&sent[PER_WINDOW..]) {
            assert!(*later - *first >= WINDOW);
        }
        // Refusals make the pauses longer.
        tokio::time::advance(WINDOW * 2).await;
        for seconds in [20, 40, 80, 80] {
            let before = Instant::now();
            pace.turned_away(None);
            pace.wait_for_turn().await;
            assert_eq!(before.elapsed().as_secs(), seconds);
        }
    }

    #[tokio::test]
    async fn answers_are_understood() {
        let base = serve(|r| {
            assert!(r.path.starts_with("/discovery/v5/en-US/GB/iphone/-/tag/"));
            assert_eq!(r.header("x-shazam-platform"), Some("IPHONE"));
            let body: Value = serde_json::from_str(&r.body).unwrap();
            if body["signature"]["samplems"].as_u64().unwrap() < 2500 {
                return Reply::json(r#"{"matches":[],"tagid":"x"}"#);
            }
            Reply::json(
                r#"{"matches":[{"id":"1"}],"track":{"title":"Sneaky Snitch","subtitle":"Kevin MacLeod",
                "isrc":"USUAN1100772","images":{"coverart":"https://is1-ssl.mzstatic.com/a.jpg"},
                "sections":[{"type":"SONG","metadata":[{"title":"Album","text":"Scoring"},
                {"title":"Released","text":"2014"}]},{"type":"RELATED"}]}}"#,
            )
        })
        .await;
        let shazam = Shazam::at(Client::new(), &base);
        let tone = fingerprint::tests::signal;
        let song = shazam.recognize(&Fingerprint::of(&tone(3))).await.unwrap().unwrap();
        assert_eq!((song.artist.as_str(), song.title.as_str()), ("Kevin MacLeod", "Sneaky Snitch"));
        assert_eq!((song.album.as_deref(), song.year.as_deref()), (Some("Scoring"), Some("2014")));
        assert_eq!(shazam.recognize(&Fingerprint::of(&tone(2))).await.unwrap(), None);
        assert_eq!(shazam.recognize(&Fingerprint::of(&[])).await.unwrap(), None);
    }
}
