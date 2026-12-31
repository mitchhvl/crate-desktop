//! Shared HTTP plumbing: one client with sane limits, and JSON requests that wait out
//! rate limits and hiccups instead of failing on the first one.

use std::time::Duration;

use reqwest::header::{HeaderMap, RETRY_AFTER, SET_COOKIE};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::util::backoff;

const MAX_JSON: usize = 32 << 20;
/// Waiting longer than this for a rate limit to pass is not worth hiding from the user.
const MAX_WAIT: Duration = Duration::from_secs(30);
/// Google does not say how long it wants to be left alone. Coming back too soon makes it
/// take longer.
const GOOGLE_PAUSE: Duration = Duration::from_secs(10 * 60);

pub fn client() -> Result<Client> {
    Client::builder()
        .user_agent(concat!("Crate/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::limited(5))
        // Also after a redirect. Only the servers of our own tests do without.
        .https_only(!cfg!(test))
        .build()
        .map_err(|e| Error::Http { service: "Network", status: None, message: format!("could not start: {e}") })
}

/// Send a request (built fresh for every attempt) and decode the JSON answer.
pub async fn json<T: DeserializeOwned>(service: &'static str, request: impl Fn() -> RequestBuilder) -> Result<T> {
    decode(service, &bytes(service, request).await?)
}

/// The same without a second chance: for callers that keep their own pace, and for
/// requests that must not be repeated.
pub async fn json_once<T: DeserializeOwned>(service: &'static str, request: RequestBuilder) -> Result<T> {
    decode(service, &attempt(service, request).await?.1)
}

/// Send something that changes data at the other end. This is not repeated when the
/// outcome is unknown, or there could be two of whatever was made; only when the service
/// says that it did nothing because we are too fast.
pub async fn change(service: &'static str, request: impl Fn() -> RequestBuilder) -> Result<Value> {
    const ATTEMPTS: u32 = 4;
    let mut tries = 0;
    loop {
        tries += 1;
        let retry_after = match attempt(service, request()).await {
            // Some have nothing to say about what they did.
            Ok((_, body)) if body.trim_ascii().is_empty() => return Ok(Value::Null),
            Ok((_, body)) => return decode(service, &body),
            Err(Error::RateLimited { retry_after, .. }) => retry_after,
            Err(error) => return Err(error),
        };
        let wait = retry_after.unwrap_or_else(|| backoff(tries, MAX_WAIT));
        if tries >= ATTEMPTS || wait > MAX_WAIT {
            return Err(Error::RateLimited { service, retry_after });
        }
        tokio::time::sleep(wait).await;
    }
}

/// The same for sites that send cookies along; those come back as "name=value".
pub async fn json_with_cookies<T: DeserializeOwned>(
    service: &'static str,
    request: impl Fn() -> RequestBuilder,
) -> Result<(T, Vec<String>)> {
    let (headers, body) = repeat(service, request).await?;
    let cookies = headers.get_all(SET_COOKIE).iter().filter_map(|c| c.to_str().ok()?.split(';').next());
    Ok((decode(service, &body)?, cookies.map(|c| c.trim().to_owned()).collect()))
}

fn decode<T: DeserializeOwned>(service: &'static str, body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).map_err(|err| {
        tracing::debug!("{service}: unexpected response: {err}");
        Error::Http { service, status: None, message: "sent a response Crate does not understand".into() }
    })
}

async fn attempt(service: &'static str, request: RequestBuilder) -> Result<(HeaderMap, Vec<u8>)> {
    match request.timeout(Duration::from_secs(45)).send().await {
        Ok(mut response) if response.status().is_success() => {
            let headers = std::mem::take(response.headers_mut());
            Ok((headers, read(service, response).await?))
        }
        Ok(response) => Err(failure(service, response).await),
        Err(err) => Err(Error::http(service)(err)),
    }
}

pub async fn bytes(service: &'static str, request: impl Fn() -> RequestBuilder) -> Result<Vec<u8>> {
    Ok(repeat(service, request).await?.1)
}

async fn repeat(service: &'static str, request: impl Fn() -> RequestBuilder) -> Result<(HeaderMap, Vec<u8>)> {
    const ATTEMPTS: u32 = 4;
    let mut tries = 0;
    loop {
        tries += 1;
        let error = match attempt(service, request()).await {
            Ok(answer) => return Ok(answer),
            Err(error) => error,
        };
        let wait = match &error {
            Error::RateLimited { retry_after, .. } => retry_after.unwrap_or_else(|| backoff(tries, MAX_WAIT)),
            Error::Http { status, .. } if status.is_none_or(|s| s >= 500) => backoff(tries - 1, MAX_WAIT),
            _ => return Err(error),
        };
        if tries >= ATTEMPTS || wait > MAX_WAIT {
            return Err(error);
        }
        tracing::debug!("{error}; trying again in {} ms", wait.as_millis());
        tokio::time::sleep(wait).await;
    }
}

async fn read(service: &'static str, mut response: Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::http(service))? {
        if body.len() + chunk.len() > MAX_JSON {
            return Err(Error::Http { service, status: None, message: "sent an unreasonably large response".into() });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Turn an error response into something readable, using the service's own words.
async fn failure(service: &'static str, response: Response) -> Error {
    let status = response.status();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
        .map(|s| Duration::from_secs(s.max(1)));
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Error::RateLimited { service, retry_after };
    }
    let body = read(service, response).await.unwrap_or_default();
    // "We're sorry... your computer or network may be sending automated queries."
    if status == StatusCode::FORBIDDEN && String::from_utf8_lossy(&body).contains("automated queries") {
        return Error::RateLimited { service, retry_after: Some(GOOGLE_PAUSE) };
    }
    let detail = serde_json::from_slice::<Value>(&body).ok().and_then(|v| describe(&v));
    let message = detail.unwrap_or_else(|| {
        format!("answered with an error ({} {})", status.as_u16(), status.canonical_reason().unwrap_or("unknown"))
    });
    Error::Http { service, status: Some(status.as_u16()), message }
}

/// The error message in the formats Spotify, TIDAL and Google use.
fn describe(body: &Value) -> Option<String> {
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(|s| s.chars().take(300).collect::<String>());
    text(&body["error_description"])
        .or_else(|| text(&body["error"]["message"]))
        .or_else(|| text(&body["errors"][0]["detail"]))
        .or_else(|| text(&body["errors"][0]["code"]))
        .or_else(|| text(&body["error"]))
        .or_else(|| text(&body["message"]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, serve};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn waits_out_rate_limits_and_gives_up_on_real_errors() {
        static HITS: AtomicUsize = AtomicUsize::new(0);
        let base = serve(|r| match r.path.as_str() {
            "/busy" if HITS.fetch_add(1, Ordering::SeqCst) == 0 => Reply::status(429).header("retry-after", "0"),
            "/busy" => Reply::json(r#"{"ok":true}"#),
            "/long" => Reply::status(429).header("retry-after", "3600"),
            _ => Reply::json(r#"{"errors":[{"detail":"No such thing"}]}"#).with_status(404),
        })
        .await;
        let http = client().unwrap();
        let ok: Value = json("Test", || http.get(format!("{base}/busy"))).await.unwrap();
        assert_eq!(ok["ok"], true);
        let long = json::<Value>("Test", || http.get(format!("{base}/long"))).await.unwrap_err();
        assert!(matches!(long, Error::RateLimited { .. }));
        let missing = json::<Value>("Test", || http.get(format!("{base}/x"))).await.unwrap_err();
        assert_eq!(missing.to_string(), "Test: No such thing");
    }

    #[tokio::test]
    async fn changes_are_not_made_twice() {
        static BUSY: AtomicUsize = AtomicUsize::new(0);
        static BROKEN: AtomicUsize = AtomicUsize::new(0);
        let base = serve(|r| match r.path.as_str() {
            "/busy" if BUSY.fetch_add(1, Ordering::SeqCst) == 0 => Reply::status(429).header("retry-after", "0"),
            "/busy" => Reply::bytes(Vec::new()).with_status(204),
            _ => {
                BROKEN.fetch_add(1, Ordering::SeqCst);
                Reply::status(502)
            }
        })
        .await;
        let http = client().unwrap();
        assert!(change("Test", || http.post(format!("{base}/busy"))).await.unwrap().is_null());
        // It may have been done before it went wrong.
        assert!(change("Test", || http.post(format!("{base}/broken"))).await.is_err());
        assert_eq!(BROKEN.load(Ordering::SeqCst), 1);
    }
}
