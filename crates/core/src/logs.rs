//! In-memory log for the Logs tab. Nothing is written to disk.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::Notify;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

use crate::util::{now_ms, redact_urls, truncate_bytes};

const CAPACITY: usize = 2000;
const MAX_LINE: usize = 4096;

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub seq: u64,
    pub ts: i64,
    pub level: &'static str,
    pub source: String,
    pub message: String,
}

#[derive(Default)]
struct Ring {
    next: u64,
    lines: VecDeque<LogLine>,
}

#[derive(Clone, Default)]
pub struct LogBuffer {
    ring: Arc<Mutex<Ring>>,
    changed: Arc<Notify>,
}

impl LogBuffer {
    fn lock(&self) -> std::sync::MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Rung for every new line.
    pub fn bell(&self) -> Arc<Notify> {
        self.changed.clone()
    }

    pub fn push(&self, level: Level, source: &str, message: &str) {
        let level = match level {
            Level::ERROR => "error",
            Level::WARN => "warning",
            Level::INFO => "info",
            _ => "debug",
        };
        let message = redact_urls(truncate_bytes(message, MAX_LINE));
        let mut ring = self.lock();
        let seq = ring.next;
        ring.next += 1;
        if ring.lines.len() == CAPACITY {
            ring.lines.pop_front();
        }
        ring.lines.push_back(LogLine { seq, ts: now_ms(), level, source: source.to_owned(), message });
        drop(ring);
        self.changed.notify_one();
    }

    /// Everything from sequence number `seq` on, plus the number to ask for next time.
    pub fn since(&self, seq: u64) -> (Vec<LogLine>, u64) {
        let ring = self.lock();
        let first = ring.lines.front().map_or(ring.next, |l| l.seq);
        let skip = usize::try_from(seq.saturating_sub(first)).unwrap_or(usize::MAX);
        (ring.lines.iter().skip(skip).cloned().collect(), ring.next)
    }

    pub fn next_seq(&self) -> u64 {
        self.lock().next
    }

    pub fn clear(&self) {
        self.lock().lines.clear();
    }

    pub fn layer(&self) -> LogLayer {
        LogLayer(self.clone())
    }

    /// Collect everything Crate logs from now on, and warnings of the libraries it uses.
    /// `CRATE_LOG` can be set to see more, and to see it in the terminal.
    pub fn install(&self) {
        let custom = std::env::var("CRATE_LOG").ok();
        let filter = custom.as_deref().unwrap_or("warn,crate_core=debug,crate_desktop=debug");
        let terminal = custom.is_some().then(|| tracing_subscriber::fmt::layer().with_writer(std::io::stderr));
        let _ = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(filter))
            .with(self.layer())
            .with(terminal)
            .try_init();
    }
}

pub struct LogLayer(LogBuffer);

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        struct Text(String);
        impl Visit for Text {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    let _ = write!(self.0, "{value:?}");
                } else {
                    let _ = write!(self.0, " {}={value:?}", field.name());
                }
            }
        }
        let meta = event.metadata();
        let mut text = Text(String::new());
        event.record(&mut text);
        let source = meta.target().rsplit("::").next().unwrap_or("crate");
        self.0.push(*meta.level(), source, &text.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_is_bounded_and_incremental() {
        let logs = LogBuffer::default();
        for i in 0..CAPACITY + 10 {
            logs.push(Level::INFO, "t", &format!("line {i}"));
        }
        let (all, next) = logs.since(0);
        assert_eq!(all.len(), CAPACITY);
        assert_eq!(all[0].message, "line 10");
        logs.push(Level::WARN, "t", "newest https://x.y/z?token=abc");
        let (new, _) = logs.since(next);
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].message, "newest https://x.y/z?…");
        assert_eq!(new[0].level, "warning");
        logs.clear();
        assert!(logs.since(0).0.is_empty());
        logs.push(Level::INFO, "t", "after clear");
        assert_eq!(logs.since(next).0.len(), 1);
    }

    #[test]
    fn tracing_events_end_up_in_the_buffer() {
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::registry().with(logs.layer());
        tracing::subscriber::with_default(subscriber, || tracing::info!(count = 3, "hello {}", "there"));
        let (lines, _) = logs.since(0);
        assert_eq!(lines[0].message, "hello there count=3");
        assert_eq!(lines[0].source, "tests");
    }
}
