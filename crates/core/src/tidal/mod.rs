//! TIDAL: sign in with the user's own account and read tracks, albums, playlists and
//! favourites through the official API.
//!
//! TIDAL offers no way for other apps to download its audio, and Crate does not try to
//! get around that. As with Spotify, the audio is found elsewhere
//! ([matcher](crate::matcher)).

mod api;

use std::sync::atomic::{AtomicBool, Ordering};

use reqwest::Client;

pub use api::{CODES, Kind, WRITE_SCOPE, parse_link};

use crate::error::Result;
use crate::oauth::{Account, Login, Provider};
use crate::vault::Vault;

const SERVICE: &str = "TIDAL";

/// Everything Crate can use. TIDAL refuses the whole sign-in (error 1002) when it is
/// asked for something that is not switched on for the user's app, so all of these can
/// be left out.
pub const SCOPES: [&str; 4] = ["playlists.read", "playlists.write", "collection.read", api::SEARCH_SCOPE];
/// What it asks for unless the user wants something else.
pub const BASICS: [&str; 3] = [SCOPES[0], SCOPES[1], SCOPES[2]];

pub struct Tidal {
    http: Client,
    api: String,
    pub account: Account,
    /// TIDAL said that this app cannot look up tracks by their code.
    no_codes: AtomicBool,
}

impl Tidal {
    pub fn new(http: Client, vault: Vault) -> Self {
        Self::at(
            http,
            vault,
            "https://login.tidal.com/authorize",
            "https://auth.tidal.com/v1/oauth2/token",
            "https://openapi.tidal.com/v2",
        )
    }

    pub fn at(http: Client, vault: Vault, authorize: &str, token: &str, api: &str) -> Self {
        let provider = Provider { service: SERVICE, secret: "tidal", authorize: authorize.into(), token: token.into() };
        let account = Account::new(http.clone(), vault, provider);
        Self { account, http, api: api.into(), no_codes: AtomicBool::new(false) }
    }

    /// Sign in; `open` shows TIDAL's own page in the browser.
    pub async fn login(&self, login: Login<'_>, open: impl FnOnce(&str) -> Result<()>) -> Result<()> {
        self.account.login(login, open).await?;
        self.no_codes.store(false, Ordering::Relaxed);
        Ok(())
    }
}
