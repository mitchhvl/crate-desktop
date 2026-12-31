//! The part of a sign-in that waits for the browser to come back to this computer.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use url::Url;
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::util::constant_time_eq;

/// What a genuine answer looks like.
pub(super) struct Expected {
    pub service: &'static str,
    pub redirect_uri: String,
    pub state: String,
}

pub(super) enum Answer {
    Code(Zeroizing<String>),
    /// The service says no, for instance because the user pressed cancel.
    Refused(Error),
    /// Not an answer to *this* login. Anyone can send requests to a local port, so
    /// these are ignored rather than allowed to end the login.
    NotOurs,
}

impl Expected {
    pub fn read_answer(&self, address: &str) -> Answer {
        let Ok(url) = Url::parse(address) else { return Answer::NotOurs };
        let param = |key: &str| url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned());
        if !param("state").is_some_and(|s| constant_time_eq(s.as_bytes(), self.state.as_bytes())) {
            return Answer::NotOurs;
        }
        if let Some(code) = param("code").filter(|c| !c.is_empty()) {
            return Answer::Code(Zeroizing::new(code));
        }
        let reason = param("error").unwrap_or_default();
        let detail = param("error_description").unwrap_or_else(|| reason.clone());
        let detail: String = detail.chars().filter(|c| !c.is_control()).take(200).collect();
        let message = match reason.as_str() {
            "access_denied" => "you did not give Crate access.".to_owned(),
            "" => "the sign-in did not return a code.".to_owned(),
            _ => format!("the sign-in was refused ({detail})."),
        };
        Answer::Refused(Error::Auth { service: self.service, message })
    }
}

pub(super) async fn listen(addresses: &[SocketAddr]) -> Result<Vec<TcpListener>> {
    let mut listeners = Vec::new();
    let mut attempts = 0;
    for address in addresses {
        let listener = loop {
            match TcpListener::bind(address).await {
                Ok(listener) => break Some(listener),
                // The system needs a moment to let go of the port of a login that has
                // only just been cancelled.
                Err(err) if err.kind() == ErrorKind::AddrInUse && attempts < 20 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                // Not every computer has IPv6, and then no browser will use it either.
                Err(err) if err.kind() != ErrorKind::AddrInUse && !listeners.is_empty() => break None,
                Err(err) => {
                    return Err(Error::invalid(format!(
                        "Port {} is in use by another program ({err}). Close it, or use another redirect address.",
                        address.port()
                    )));
                }
            }
        };
        listeners.extend(listener);
    }
    Ok(listeners)
}

pub(super) async fn wait_for_browser(
    listeners: Vec<TcpListener>,
    expected: Arc<Expected>,
) -> Result<Zeroizing<String>> {
    let Some(first) = listeners.first() else { return std::future::pending().await };
    let second = listeners.get(1);
    // Browsers open spare connections that stay silent, so every connection is handled
    // on its own instead of one after the other.
    let mut connections = JoinSet::new();
    loop {
        let socket = tokio::select! {
            socket = first.accept() => socket,
            socket = async {
                match second {
                    Some(listener) => listener.accept().await,
                    None => std::future::pending().await,
                }
            } => socket,
            Some(done) = connections.join_next() => match done {
                Ok(Ok(Some(Answer::Code(code)))) => return Ok(code),
                Ok(Ok(Some(Answer::Refused(err)))) => return Err(err),
                _ => continue,
            },
        };
        let Ok((mut socket, _)) = socket else {
            // Out of file handles, for instance: trying again at once would not help.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        if connections.len() < 32 {
            let expected = expected.clone();
            connections.spawn(async move {
                tokio::time::timeout(Duration::from_secs(10), answer(&mut socket, &expected)).await
            });
        }
    }
}

/// Handle one request from the browser.
async fn answer(socket: &mut TcpStream, login: &Expected) -> Option<Answer> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 || head.len() + n > 16 << 10 {
            return None;
        }
        head.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut words = head.lines().next()?.split(' ');
    let (method, target) = (words.next()?, words.next()?);
    let expected = Url::parse(&login.redirect_uri).ok()?;
    let received = expected.join(target).ok()?;
    let right_place = method == "GET" && target.starts_with('/') && received.path() == expected.path();
    let result = if right_place { login.read_answer(received.as_str()) } else { Answer::NotOurs };
    let service = login.service;
    let (status, title, text) = match &result {
        Answer::Code(_) => {
            ("200 OK", format!("{service} is connected"), "You can close this window and go back to Crate.")
        }
        Answer::Refused(_) => {
            ("200 OK", format!("{service} is not connected"), "Go back to Crate to see what happened.")
        }
        Answer::NotOurs => {
            ("404 Not Found", "Nothing here".to_owned(), "This page does not belong to the current sign-in.")
        }
    };
    let page = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Crate</title>\
         <style>body{{font:16px system-ui;background:#111;color:#eee;display:grid;place-content:center;\
         height:90vh;text-align:center}}</style><h1>{title}</h1><p>{text}</p></html>"
    );
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\nCache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = socket.write_all(reply.as_bytes()).await;
    let _ = socket.shutdown().await;
    Some(result)
}
