//! A tiny HTTP server for tests: enough to stand in for GitHub, TIDAL or Spotify.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::cookies::{CookieStore, Jar};
use crate::platform::Platform;

/// The cookies of someone who is signed in to a site.
pub async fn jar(platform: Platform, cookies: &[(&str, &str)]) -> Jar {
    let site = match platform {
        Platform::Deezer => "deezer.com",
        Platform::Soundcloud => "soundcloud.com",
        _ => "youtube.com",
    };
    let dir = tempfile::tempdir().unwrap();
    let store = CookieStore::open(dir.path().join("index.json"), crate::vault::in_memory(dir.path()));
    let line = |(name, value): &(&str, &str)| format!(".{site}\tTRUE\t/\tTRUE\t4000000000\t{name}\t{value}\n");
    store.add(None, "", &cookies.iter().map(line).collect::<String>()).await.unwrap();
    store.jar(platform).await.unwrap().unwrap()
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    /// Path including the query string.
    pub path: String,
    pub headers: String,
    pub body: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

pub struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    pub fn json(body: &str) -> Self {
        Self::bytes(body.as_bytes().to_vec()).header("content-type", "application/json")
    }
    pub fn bytes(body: Vec<u8>) -> Self {
        Self { status: 200, headers: Vec::new(), body }
    }
    pub fn status(status: u16) -> Self {
        Self { status, headers: Vec::new(), body: b"{}".to_vec() }
    }
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }
}

/// Serve requests with `handler` until the test ends. Returns the base URL.
pub async fn serve(handler: impl Fn(Request) -> Reply + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let Ok(n) = socket.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
                let (first, headers) = head.split_once("\r\n").unwrap_or((&head, ""));
                let mut words = first.split(' ');
                let mut request = Request {
                    method: words.next().unwrap_or_default().into(),
                    path: words.next().unwrap_or_default().into(),
                    headers: headers.into(),
                    body: String::new(),
                };
                let length = request.header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0usize);
                while raw.len() < head_end + 4 + length {
                    let Ok(n) = socket.read(&mut chunk).await else { return };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                request.body = String::from_utf8_lossy(&raw[head_end + 4..]).into_owned();
                let reply = handler(request);
                let mut head = format!(
                    "HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for (name, value) in &reply.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&reply.body).await;
            });
        }
    });
    base
}
