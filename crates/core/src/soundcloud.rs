//! The user's own account at SoundCloud: who is signed in, and making playlists. Reading,
//! searching and downloading is up to [yt-dlp](crate::ytdlp).

use reqwest::header::AUTHORIZATION;
use reqwest::{Client, Method};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::cookies::{Jar, SiteProfile};
use crate::error::{Error, Result};
use crate::http;

const SERVICE: &str = "SoundCloud";
/// What fits in a playlist.
pub const MOST_TRACKS: usize = 500;

/// A playlist Crate has made.
#[derive(Debug, Clone, PartialEq)]
pub struct Made {
    pub id: String,
    pub url: String,
}

pub struct SoundCloud {
    http: Client,
    api: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Me {
    username: Option<String>,
    permalink: Option<String>,
    consumer_subscription: Option<Subscription>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Subscription {
    product: Option<Product>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Product {
    id: Option<String>,
}

impl SoundCloud {
    pub fn new(http: Client) -> Self {
        Self::at(http, "https://api-v2.soundcloud.com")
    }

    pub fn at(http: Client, api: &str) -> Self {
        Self { http, api: api.into() }
    }

    /// Ask something as the user. With a `body`, it is something that changes data.
    async fn ask(&self, jar: &Jar, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let token = jar.value("oauth_token").ok_or(Error::SignedOut(SERVICE))?;
        let token = Zeroizing::new(format!("OAuth {}", token.as_str()));
        let request =
            || self.http.request(method.clone(), format!("{}{path}", self.api)).header(AUTHORIZATION, token.as_str());
        let answer = match body {
            None => http::json(SERVICE, request).await,
            Some(body) => http::change(SERVICE, || request().json(body)).await,
        };
        answer.map_err(|err| match err {
            Error::Http { status: Some(401), .. } => Error::SignedOut(SERVICE),
            // This is where it wants to see that a person is asking.
            Error::Http { status: Some(403), .. } if body.is_some() => Error::Auth {
                service: SERVICE,
                message: "did not let Crate change your playlists. It often stops programs from doing that; on \
                          soundcloud.com itself it works."
                    .into(),
            },
            err => err,
        })
    }

    async fn me(&self, jar: &Jar) -> Result<Me> {
        let me = self.ask(jar, Method::GET, "/me", None).await?;
        serde_json::from_value(me).map_err(|_| odd("sent a response Crate does not understand"))
    }

    /// Make a new playlist that only the user can see, with these tracks in it.
    pub async fn create_playlist(&self, jar: &Jar, title: &str, description: &str, tracks: &[String]) -> Result<Made> {
        let body = json!({ "playlist": {
            "title": title, "description": description, "sharing": "private", "tracks": numbers(tracks)?,
            "_resource_type": "playlist",
        }});
        let made = self.ask(jar, Method::POST, "/playlists", Some(&body)).await?;
        let made = if made["playlist"].is_object() { &made["playlist"] } else { &made };
        let (Some(id), Some(page)) = (made["id"].as_u64(), made["permalink_url"].as_str()) else {
            return Err(odd("did not make the playlist"));
        };
        // A private playlist has a word in its address that opens it.
        let word = made["secret_token"].as_str().filter(|w| w.starts_with("s-") && !page.contains(*w));
        let url = word.map_or_else(|| page.to_owned(), |word| format!("{page}/{word}"));
        Ok(Made { id: id.to_string(), url })
    }

    /// Add tracks to a playlist that Crate has made. SoundCloud only takes complete lists,
    /// so this first makes sure that it knows everything that is in there now.
    pub async fn add_to_playlist(&self, jar: &Jar, playlist: &str, tracks: &[String]) -> Result<()> {
        let path = format!("/playlists/{}", numbers(&[playlist.to_owned()])?[0]);
        let now = self.ask(jar, Method::GET, &format!("{path}?representation=full"), None).await?;
        let known: Vec<u64> = now["tracks"].as_array().into_iter().flatten().filter_map(|t| t["id"].as_u64()).collect();
        if now["track_count"].as_u64() != u64::try_from(known.len()).ok() {
            return Err(odd("did not say what is in the playlist now, so nothing was changed"));
        }
        let new: Vec<u64> = numbers(tracks)?.into_iter().filter(|id| !known.contains(id)).collect();
        if new.is_empty() {
            return Ok(());
        }
        let all: Vec<u64> = known.into_iter().chain(new).collect();
        if all.len() > MOST_TRACKS {
            return Err(Error::invalid(format!("A SoundCloud playlist has room for {MOST_TRACKS} tracks.")));
        }
        let body = json!({ "playlist": { "tracks": all } });
        self.ask(jar, Method::PUT, &path, Some(&body)).await.map(drop)
    }

    pub async fn profile(&self, jar: &Jar) -> Result<SiteProfile> {
        let me = self.me(jar).await?;
        let product = me.consumer_subscription.and_then(|s| s.product).and_then(|p| p.id).unwrap_or_default();
        // Only Go+ comes with better sound.
        let (premium, plan) = match product.as_str() {
            "" => (None, None),
            id if id.contains("high-tier") => (Some(true), Some("Go+")),
            id if id.contains("mid-tier") => (Some(false), Some("Go")),
            _ => (Some(false), None),
        };
        Ok(SiteProfile { name: me.username, premium, plan: plan.map(str::to_owned) })
    }

    /// The page that lists the user's playlists.
    pub async fn playlists_page(&self, jar: &Jar) -> Result<String> {
        let name = self.me(jar).await?.permalink.unwrap_or_default();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            return Err(Error::NotFound("Your SoundCloud page"));
        }
        Ok(format!("https://soundcloud.com/{name}/sets"))
    }
}

fn odd(message: &str) -> Error {
    Error::Http { service: SERVICE, status: None, message: message.into() }
}

fn numbers(ids: &[String]) -> Result<Vec<u64>> {
    ids.iter().map(|id| id.parse().map_err(|_| Error::NotFound("This track"))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Platform;
    use crate::testing::{Reply, Request, serve};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn jar() -> Jar {
        crate::testing::jar(Platform::Soundcloud, &[("oauth_token", "2-123-secret")]).await
    }

    #[tokio::test]
    async fn the_account_is_recognised() {
        let jar = jar().await;
        let base = serve(|r| {
            assert_eq!(r.header("authorization"), Some("OAuth 2-123-secret"));
            Reply::json(
                r#"{"username":"DJ Test","permalink":"dj-test","city":null,
                    "consumer_subscription":{"product":{"id":"consumer-high-tier"}}}"#,
            )
        })
        .await;
        let site = SoundCloud::at(Client::new(), &base);
        let profile = site.profile(&jar).await.unwrap();
        assert_eq!(
            (profile.name.as_deref(), profile.premium, profile.plan.as_deref()),
            (Some("DJ Test"), Some(true), Some("Go+"))
        );
        assert_eq!(site.playlists_page(&jar).await.unwrap(), "https://soundcloud.com/dj-test/sets");

        let base = serve(|_| Reply::status(401)).await;
        let err = SoundCloud::at(Client::new(), &base).profile(&jar).await.unwrap_err();
        assert!(matches!(err, Error::SignedOut(_)), "{err}");
        let base = serve(|_| Reply::json(r#"{"username":"x","permalink":"../evil"}"#)).await;
        let odd = SoundCloud::at(Client::new(), &base);
        assert_eq!(odd.profile(&jar).await.unwrap().premium, None);
        assert!(odd.playlists_page(&jar).await.is_err());
    }

    #[tokio::test]
    async fn a_playlist_is_never_shortened() {
        static CHANGES: AtomicUsize = AtomicUsize::new(0);
        let jar = jar().await;
        let answer = |r: Request| {
            let body: Value = serde_json::from_str(&r.body).unwrap_or_default();
            Reply::json(
                &match (r.method.as_str(), r.path.as_str()) {
                    ("POST", "/playlists") => {
                        let list = &body["playlist"];
                        assert_eq!((&list["sharing"], &list["tracks"]), (&json!("private"), &json!([11, 12])));
                        json!({"id": 7, "permalink_url": "https://soundcloud.com/me/sets/new", "secret_token": "s-abc"})
                    }
                    ("GET", "/playlists/7?representation=full") => {
                        json!({"id": 7, "track_count": 2, "tracks": [{"id": 11, "title": "x"}, {"id": 12}]})
                    }
                    // One of these three is not in the answer.
                    ("GET", "/playlists/8?representation=full") => {
                        json!({"track_count": 3, "tracks": [{"id": 1}, {"id": 2}]})
                    }
                    ("PUT", "/playlists/7") => {
                        CHANGES.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(body, json!({"playlist": {"tracks": [11, 12, 13]}}));
                        json!({})
                    }
                    (method, path) => panic!("unexpected: {method} {path}"),
                }
                .to_string(),
            )
        };
        let base = serve(answer).await;
        let site = SoundCloud::at(Client::new(), &base);
        let ids = |ids: &[&str]| ids.iter().map(|i| (*i).to_owned()).collect::<Vec<_>>();
        let made = site.create_playlist(&jar, "New", "", &ids(&["11", "12"])).await.unwrap();
        assert_eq!(made, Made { id: "7".into(), url: "https://soundcloud.com/me/sets/new/s-abc".into() });
        site.add_to_playlist(&jar, "7", &ids(&["12", "13"])).await.unwrap();
        // Everything is in there already.
        site.add_to_playlist(&jar, "7", &ids(&["11"])).await.unwrap();
        let err = site.add_to_playlist(&jar, "8", &ids(&["13"])).await.unwrap_err();
        assert!(err.to_string().contains("nothing was changed"), "{err}");
        assert!(site.add_to_playlist(&jar, "7/../8", &ids(&["13"])).await.is_err());
        assert_eq!(CHANGES.load(Ordering::SeqCst), 1);

        let base =
            serve(|_| Reply::json(r#"{"url":"https://geo.captcha-delivery.com/captcha/"}"#).with_status(403)).await;
        let err = SoundCloud::at(Client::new(), &base).create_playlist(&jar, "N", "", &[]).await.unwrap_err();
        assert!(err.to_string().contains("stops programs"), "{err}");
    }
}
