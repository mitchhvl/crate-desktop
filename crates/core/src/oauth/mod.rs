//! Signing in with the user's own browser: the OAuth authorization code flow with PKCE
//! (RFC 7636) and a loopback redirect (RFC 8252). There is no client secret and Crate
//! never sees the password: signing in happens on the service's own page.

mod loopback;
pub mod redirect;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::http::json;
use crate::util::{now_ms, random_bytes};
use crate::vault::Vault;
use loopback::{Answer, Expected, listen, wait_for_browser};
use redirect::Redirect;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Where a service handles signing in, and where its session is kept.
pub struct Provider {
    pub service: &'static str,
    /// Name of the session in the vault.
    pub secret: &'static str,
    pub authorize: String,
    pub token: String,
}

/// What to sign in with.
#[derive(Clone, Copy)]
pub struct Login<'a> {
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    /// Separated by spaces.
    pub scopes: &'a str,
}

/// What is kept (encrypted) between runs.
#[derive(Clone, Serialize, Deserialize)]
struct Session {
    client_id: String,
    access: Zeroizing<String>,
    refresh: Option<Zeroizing<String>>,
    /// Milliseconds since the epoch.
    expires_at: i64,
    #[serde(default)]
    profile: Profile,
    /// What the user allowed. Sessions of version 0.2 did not keep this.
    #[serde(default)]
    scopes: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub username: Option<String>,
    pub country: Option<String>,
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: Zeroizing<String>,
    refresh_token: Option<Zeroizing<String>>,
    expires_in: Option<i64>,
    scope: Option<String>,
}

/// A sign-in waiting for the browser to come back.
struct Attempt {
    url: String,
    client_id: String,
    scopes: String,
    verifier: Zeroizing<String>,
    expected: Arc<Expected>,
}

struct Pending {
    url: String,
    paste: mpsc::Sender<String>,
    cancel: CancellationToken,
}

/// The user's account at one service.
pub struct Account {
    http: Client,
    provider: Provider,
    vault: Vault,
    session: tokio::sync::Mutex<Option<Session>>,
    pending: Mutex<Option<Pending>>,
    /// The service does not accept the session any more.
    ended: AtomicBool,
    /// Called when that changes.
    listener: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Account {
    pub fn new(http: Client, vault: Vault, provider: Provider) -> Self {
        Self {
            http,
            provider,
            vault,
            session: tokio::sync::Mutex::default(),
            pending: Mutex::default(),
            ended: AtomicBool::new(false),
            listener: OnceLock::new(),
        }
    }

    /// Is an account linked? Does not open the vault, so it never causes a prompt.
    pub fn is_linked(&self) -> bool {
        self.vault.contains(self.provider.secret)
    }

    /// An account is linked, but only signing in again makes it work.
    pub fn is_ended(&self) -> bool {
        self.is_linked() && self.ended.load(Ordering::Relaxed)
    }

    fn set_ended(&self, ended: bool) {
        if self.ended.swap(ended, Ordering::Relaxed) != ended
            && let Some(tell) = self.listener.get()
        {
            tell();
        }
    }

    /// Have `listener` called whenever the service ends the session.
    pub fn on_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        let _ = self.listener.set(Box::new(listener));
    }

    pub fn is_signing_in(&self) -> bool {
        self.pending().is_some()
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Option<Pending>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn auth(&self, message: &str) -> Error {
        Error::Auth { service: self.provider.service, message: message.into() }
    }

    /// Something that only signing in again can solve.
    fn again(&self, reason: &str) -> Error {
        self.auth(&format!("{reason}. Sign in again under Accounts → {}.", self.provider.service))
    }

    fn over(&self, reason: &str) -> Error {
        self.set_ended(true);
        self.again(reason)
    }

    fn prepare(&self, login: Login<'_>) -> Result<Attempt> {
        let service = self.provider.service;
        if login.client_id.is_empty() {
            return Err(Error::invalid(format!("Enter the Client ID of your {service} developer app first.")));
        }
        let verifier = Zeroizing::new(URL_SAFE_NO_PAD.encode(random_bytes::<48>()));
        let state = URL_SAFE_NO_PAD.encode(random_bytes::<24>());
        let url = Url::parse_with_params(
            &self.provider.authorize,
            [
                ("response_type", "code"),
                ("client_id", login.client_id),
                ("redirect_uri", login.redirect_uri),
                ("scope", login.scopes),
                ("code_challenge_method", "S256"),
                ("code_challenge", &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))),
                ("state", &state),
            ],
        )
        .map_err(|_| Error::invalid(format!("could not build the {service} sign-in address")))?;
        Ok(Attempt {
            url: url.into(),
            client_id: login.client_id.into(),
            scopes: login.scopes.into(),
            verifier,
            expected: Arc::new(Expected { service, redirect_uri: login.redirect_uri.into(), state }),
        })
    }

    /// Run a complete sign-in: `open` shows the service's page, then this waits for the
    /// answer to arrive on the loopback address or through [paste](Self::paste).
    pub async fn login(&self, login: Login<'_>, open: impl FnOnce(&str) -> Result<()>) -> Result<()> {
        let attempt = self.prepare(login)?;
        let addresses = match redirect::check(login.redirect_uri)? {
            Redirect::Loopback(addresses) => addresses,
            Redirect::Manual => Vec::new(),
        };
        let (paste, pasted) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        self.cancel_login();
        *self.pending() = Some(Pending { url: attempt.url.clone(), paste, cancel: cancel.clone() });
        let result = async {
            let session = tokio::select! {
                session = self.sign_in(&attempt, &addresses, pasted, open) => session?,
                () = cancel.cancelled() => return Err(Error::Cancelled),
            };
            self.save(&session).await?;
            *self.session.lock().await = Some(session);
            self.set_ended(false);
            tracing::info!("{} account linked", self.provider.service);
            Ok(())
        }
        .await;
        let mut pending = self.pending();
        // After a cancel this may already belong to the next sign-in.
        if !cancel.is_cancelled() {
            *pending = None;
        }
        result
    }

    async fn sign_in(
        &self,
        attempt: &Attempt,
        addresses: &[SocketAddr],
        mut pasted: mpsc::Receiver<String>,
        open: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Session> {
        // Listen before the browser opens, so the answer cannot come too early.
        let listeners = listen(addresses).await?;
        open(&attempt.url)?;
        let answers = wait_for_browser(listeners, attempt.expected.clone());
        tokio::pin!(answers);
        let timeout = tokio::time::sleep(LOGIN_TIMEOUT);
        tokio::pin!(timeout);
        let code = loop {
            tokio::select! {
                code = &mut answers => break code?,
                Some(address) = pasted.recv() => match attempt.expected.read_answer(&address) {
                    Answer::Code(code) => break code,
                    Answer::Refused(err) => return Err(err),
                    // Checked before it was accepted; see `paste`.
                    Answer::NotOurs => {}
                },
                () = &mut timeout => {
                    return Err(self.auth("the sign-in took too long. Please try again."));
                }
            }
        };
        let answer = self
            .request_token(&[
                ("grant_type", "authorization_code"),
                ("client_id", &attempt.client_id),
                ("code", &code),
                ("redirect_uri", &attempt.expected.redirect_uri),
                ("code_verifier", &attempt.verifier),
                ("scope", &attempt.scopes),
            ])
            .await?;
        Ok(Session {
            client_id: attempt.client_id.clone(),
            access: answer.access_token,
            refresh: answer.refresh_token,
            expires_at: expiry(answer.expires_in),
            profile: Profile::default(),
            scopes: answer.scope.filter(|s| !s.is_empty()).or_else(|| Some(attempt.scopes.clone())),
        })
    }

    /// The page to sign in on, for when the browser did not open or was closed.
    pub fn login_page(&self) -> Option<String> {
        self.pending().as_ref().map(|p| p.url.clone())
    }

    /// For redirect addresses Crate cannot listen on: the user pastes the address the
    /// browser ended up at.
    pub fn paste(&self, address: &str) -> Result<()> {
        let pending = self.pending();
        let Some(pending) = pending.as_ref() else {
            return Err(Error::invalid(format!("Start the {} sign-in first.", self.provider.service)));
        };
        let address = address.trim();
        let complete = Url::parse(address).is_ok_and(|u| {
            let has = |key: &str| u.query_pairs().any(|(k, _)| k == key);
            has("state") && (has("code") || has("error"))
        });
        if !complete || address.len() > 8192 {
            return Err(Error::invalid(
                "Paste the complete address from the browser's address bar; it contains “code=” and “state=”.",
            ));
        }
        pending.paste.try_send(address.to_owned()).map_err(|_| Error::invalid("The sign-in is no longer active."))
    }

    pub fn cancel_login(&self) {
        if let Some(pending) = self.pending().take() {
            pending.cancel.cancel();
        }
    }

    async fn request_token(&self, form: &[(&str, &str)]) -> Result<TokenAnswer> {
        json(self.provider.service, || self.http.post(&self.provider.token).form(form)).await
    }

    async fn save(&self, session: &Session) -> Result<()> {
        let json = serde_json::to_vec(session).map_err(|_| self.auth("could not save the session"))?;
        self.vault.put(self.provider.secret, Zeroizing::new(json).as_slice()).await
    }

    async fn load<'a>(&self, slot: &'a mut Option<Session>) -> Result<&'a mut Session> {
        if slot.is_none() {
            let raw = self.vault.get(self.provider.secret).await?.ok_or_else(|| {
                self.auth(&format!("no account is linked. Go to Accounts → {} to sign in.", self.provider.service))
            })?;
            *slot = Some(serde_json::from_slice(&raw).map_err(|_| self.over("the saved session is damaged"))?);
        }
        slot.as_mut().ok_or_else(|| self.auth("no account is linked"))
    }

    /// A valid access token, renewing it when needed. `rejected` is a token the API
    /// has just refused.
    pub async fn access(&self, rejected: Option<&str>) -> Result<Zeroizing<String>> {
        // The lock is held during a renewal, so parallel requests wait for one result
        // instead of each using up the refresh token.
        let mut slot = self.session.lock().await;
        let session = self.load(&mut slot).await?;
        let fresh = session.expires_at > now_ms() + 60_000;
        if fresh && rejected.is_none_or(|r| r != session.access.as_str()) {
            return Ok(session.access.clone());
        }
        let Some(refresh) = session.refresh.clone() else {
            return Err(self.over("the session has expired"));
        };
        let mut form =
            vec![("grant_type", "refresh_token"), ("client_id", &session.client_id), ("refresh_token", &refresh)];
        if let Some(scopes) = &session.scopes {
            form.push(("scope", scopes));
        }
        let answer = self.request_token(&form).await.map_err(|err| match err {
            Error::Http { status: Some(400 | 401), .. } => self.over("the session has expired or was revoked"),
            other => other,
        })?;
        session.access = answer.access_token;
        // Some services leave the refresh token as it is and do not send it again.
        if let Some(renewed) = answer.refresh_token {
            session.refresh = Some(renewed);
        }
        session.expires_at = expiry(answer.expires_in);
        self.set_ended(false);
        if let Err(err) = self.save(session).await {
            tracing::warn!("could not save the renewed {} session: {err}", self.provider.service);
        }
        Ok(session.access.clone())
    }

    /// Did the user allow this when signing in? If that is not known, it is worth a try.
    pub async fn allows(&self, scope: &str) -> Result<bool> {
        let mut slot = self.session.lock().await;
        let session = self.load(&mut slot).await?;
        Ok(session.scopes.as_deref().is_none_or(|all| all.split_whitespace().any(|s| s == scope)))
    }

    /// Fail with a clear message if they did not.
    pub async fn require(&self, scope: &str, purpose: &str) -> Result<()> {
        if self.allows(scope).await? {
            return Ok(());
        }
        Err(self.again(&format!("Crate may not {purpose}, because “{scope}” was off when you signed in")))
    }

    /// Remember who this is. A nice-to-have, so problems are only worth a log line.
    pub async fn set_profile(&self, profile: Result<Profile>) {
        let profile = match profile {
            Ok(profile) => profile,
            Err(err) => return tracing::warn!("could not read the {} profile: {err}", self.provider.service),
        };
        let mut slot = self.session.lock().await;
        let Some(session) = slot.as_mut() else { return };
        session.profile = profile;
        if let Err(err) = self.save(session).await {
            tracing::warn!("could not save the {} profile: {err}", self.provider.service);
        }
    }

    /// Who is signed in, as far as known without opening the vault.
    pub async fn known_profile(&self) -> Option<Profile> {
        self.session.lock().await.as_ref().map(|s| s.profile.clone())
    }

    /// What the user allowed, as far as known without opening the vault.
    pub async fn known_scopes(&self) -> Option<Vec<String>> {
        let slot = self.session.lock().await;
        slot.as_ref()?.scopes.as_deref().map(|all| all.split_whitespace().map(str::to_owned).collect())
    }

    /// Forget the account and everything stored about it.
    pub async fn unlink(&self) -> Result<()> {
        self.cancel_login();
        *self.session.lock().await = None;
        self.vault.remove(self.provider.secret)?;
        self.set_ended(false);
        Ok(())
    }
}

fn expiry(seconds: Option<i64>) -> i64 {
    now_ms() + seconds.unwrap_or(3600).clamp(60, 30 * 86_400) * 1000
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::{Reply, serve};
    use crate::vault::in_memory;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::{TcpListener, TcpStream};

    /// A free port that is above the 1024 minimum.
    pub(crate) async fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
    }

    pub(crate) fn param(url: &str, key: &str) -> String {
        Url::parse(url).unwrap().query_pairs().find(|(k, _)| k == key).unwrap().1.into_owned()
    }

    struct Server {
        account: Arc<Account>,
        renewals: Arc<AtomicUsize>,
        _dir: tempfile::TempDir,
    }

    async fn server() -> Server {
        let renewals = Arc::new(AtomicUsize::new(0));
        let count = renewals.clone();
        let base = serve(move |r| {
            assert_eq!(r.path, "/token");
            let form: HashMap<_, _> = url::form_urlencoded::parse(r.body.as_bytes()).into_owned().collect();
            assert_eq!(form["client_id"], "client");
            match form["grant_type"].as_str() {
                "authorization_code" if form["code"] == "good" => {
                    assert!(form["code_verifier"].len() >= 43 && !form.contains_key("client_secret"));
                    Reply::json(r#"{"access_token":"one","refresh_token":"r1","expires_in":86400}"#)
                }
                // TIDAL has done this for a while.
                "authorization_code" if form["code"] == "no-refresh" => {
                    Reply::json(r#"{"access_token":"one","expires_in":14400,"scope":"read"}"#)
                }
                "refresh_token" if form["refresh_token"] == "r1" => {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    Reply::json(&format!(r#"{{"access_token":"renewed{n}","expires_in":86400}}"#))
                }
                _ => Reply::json(r#"{"error":"invalid_grant"}"#).with_status(400),
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = Provider {
            service: "Test",
            secret: "test",
            authorize: format!("{base}/authorize"),
            token: format!("{base}/token"),
        };
        let account = Account::new(Client::new(), in_memory(dir.path()), provider);
        Server { account: Arc::new(account), renewals, _dir: dir }
    }

    fn with(redirect_uri: &str) -> Login<'_> {
        Login { client_id: "client", redirect_uri, scopes: "read write" }
    }

    #[tokio::test]
    async fn a_complete_login_with_noise_from_other_programs() {
        let s = server().await;
        let port = free_port().await;
        let redirect = format!("http://127.0.0.1:{port}/callback");
        let back = redirect.clone();
        s.account
            .login(with(&redirect), move |url| {
                let state = param(url, "state");
                assert_eq!(param(url, "code_challenge_method"), "S256");
                assert_eq!(param(url, "redirect_uri"), back);
                assert_eq!(param(url, "scope"), "read write");
                tokio::spawn(async move {
                    let http = Client::new();
                    let status = |u: String| {
                        let http = http.clone();
                        async move { http.get(u).send().await.unwrap().status().as_u16() }
                    };
                    // A silent connection, a wrong page and a forged answer come first.
                    let _silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                    assert_eq!(status(format!("http://127.0.0.1:{port}/favicon.ico")).await, 404);
                    assert_eq!(status(format!("{back}?code=evil&state=guess")).await, 404);
                    assert_eq!(status(format!("{back}?code=good&state={state}")).await, 200);
                });
                Ok(())
            })
            .await
            .unwrap();
        assert!(s.account.is_linked() && !s.account.is_signing_in());
        assert_eq!(s.account.access(None).await.unwrap().as_str(), "one");
        assert!(TcpListener::bind(("127.0.0.1", port)).await.is_ok(), "the port is free again");
    }

    #[tokio::test]
    async fn the_address_can_be_pasted_instead() {
        let s = server().await;
        assert!(s.account.paste("https://example.com/cb?code=good&state=x").is_err(), "no login is active");
        let account = s.account.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let login = tokio::spawn(async move {
            account
                .login(with("https://example.com/cb"), |url| {
                    let _ = tx.send(param(url, "state"));
                    Ok(())
                })
                .await
        });
        let state = rx.await.unwrap();
        assert_eq!(param(&s.account.login_page().unwrap(), "state"), state);
        assert!(s.account.paste("good").is_err());
        assert!(s.account.paste("https://example.com/cb?code=good").is_err());
        s.account.paste("https://example.com/cb?code=evil&state=wrong").unwrap();
        s.account.paste(&format!(" https://example.com/cb?code=good&state={state} ")).unwrap();
        login.await.unwrap().unwrap();
        assert!(s.account.is_linked() && s.account.login_page().is_none());
    }

    #[tokio::test]
    async fn refusals_and_cancelling_end_the_login() {
        let s = server().await;
        let port = free_port().await;
        let redirect = format!("http://localhost:{port}/");
        let back = redirect.clone();
        let err = s
            .account
            .login(with(&redirect), move |url| {
                let state = param(url, "state");
                tokio::spawn(async move {
                    let _ = reqwest::get(format!("{back}?error=access_denied&state={state}")).await;
                });
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("did not give Crate access"), "{err}");

        let account = s.account.clone();
        let mut login = tokio::spawn(async move { account.login(with(&redirect), |_| Ok(())).await });
        tokio::select! {
            early = &mut login => panic!("the login ended too early: {early:?}"),
            () = async {
                while !s.account.is_signing_in() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }
        s.account.cancel_login();
        assert!(matches!(login.await.unwrap(), Err(Error::Cancelled)));
        assert!(!s.account.is_linked());
        let nobody = Login { client_id: "", redirect_uri: "http://127.0.0.1:9999/", scopes: "" };
        assert!(s.account.login(nobody, |_| Ok(())).await.is_err());
    }

    #[tokio::test]
    async fn a_new_login_takes_over_from_the_one_before() {
        let s = server().await;
        let redirect = format!("http://localhost:{}/", free_port().await);
        let begin = || {
            let (account, redirect) = (s.account.clone(), redirect.clone());
            let (tx, opened) = tokio::sync::oneshot::channel();
            let login = tokio::spawn(async move {
                let open = |url: &str| tx.send(param(url, "state")).map_err(Error::invalid);
                account.login(with(&redirect), open).await
            });
            async move { (opened.await.expect("the browser opens"), login) }
        };
        let (_, first) = begin().await;
        let (state, second) = begin().await;
        assert!(matches!(first.await.unwrap(), Err(Error::Cancelled)));
        // The end of the first one must not be mistaken for the end of the second.
        assert!(s.account.is_signing_in());
        s.account.paste(&format!("{redirect}?code=good&state={state}")).unwrap();
        second.await.unwrap().unwrap();
        assert!(s.account.is_linked() && !s.account.is_signing_in());
    }

    #[tokio::test]
    async fn a_port_that_stays_in_use_is_reported() {
        let s = server().await;
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect = format!("http://127.0.0.1:{}/", taken.local_addr().unwrap().port());
        let err = s.account.login(with(&redirect), |_| panic!("too early")).await.unwrap_err();
        assert!(err.to_string().contains("in use by another program"), "{err}");
        assert!(!s.account.is_signing_in());
    }

    async fn sign_in(s: &Server, code: &'static str) {
        let redirect = format!("http://127.0.0.1:{}/cb", free_port().await);
        let back = redirect.clone();
        s.account
            .login(with(&redirect), move |url| {
                let state = param(url, "state");
                tokio::spawn(async move { reqwest::get(format!("{back}?code={code}&state={state}")).await });
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sessions_are_renewed_once_and_survive_a_restart() {
        let s = server().await;
        sign_in(&s, "good").await;
        s.account.set_profile(Ok(Profile { username: Some("dj".into()), country: None })).await;
        // Ten requests find out at the same time that the token no longer works.
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..10 {
            let account = s.account.clone();
            calls.spawn(async move { account.access(Some("one")).await.unwrap().to_string() });
        }
        while let Some(token) = calls.join_next().await {
            assert_eq!(token.unwrap(), "renewed0");
        }
        assert_eq!(s.renewals.load(Ordering::SeqCst), 1);

        // As after a restart: nothing in memory, everything from the vault.
        *s.account.session.lock().await = None;
        assert_eq!(s.account.access(None).await.unwrap().as_str(), "renewed0");
        assert_eq!(s.account.known_profile().await.unwrap().username.as_deref(), Some("dj"));

        s.account.unlink().await.unwrap();
        assert!(!s.account.is_linked());
        assert!(matches!(s.account.access(None).await, Err(Error::Auth { .. })));
    }

    #[tokio::test]
    async fn a_session_that_cannot_be_renewed_works_until_it_ends() {
        let s = server().await;
        sign_in(&s, "no-refresh").await;
        assert_eq!(s.account.access(None).await.unwrap().as_str(), "one");
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        s.account.on_change(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        s.account.session.lock().await.as_mut().unwrap().expires_at = now_ms();
        let err = s.account.access(None).await.unwrap_err();
        assert!(err.to_string().contains("Sign in again"), "{err}");
        assert_eq!(s.renewals.load(Ordering::SeqCst), 0);
        assert!(s.account.access(None).await.is_err());
        assert!(s.account.is_linked() && s.account.is_ended());
        assert_eq!(told.load(Ordering::SeqCst), 1, "said once, not for every request");
        // Signing in once more is all it takes.
        sign_in(&s, "good").await;
        assert_eq!(s.account.access(None).await.unwrap().as_str(), "one");
        assert!(!s.account.is_ended());
        // The service ended it from its side.
        s.account.session.lock().await.as_mut().unwrap().refresh = Some(Zeroizing::new("revoked".into()));
        assert!(s.account.access(Some("one")).await.unwrap_err().to_string().contains("revoked"));
        assert!(s.account.is_ended());
        s.account.unlink().await.unwrap();
        assert!(!s.account.is_ended());
    }

    #[tokio::test]
    async fn what_was_not_allowed_is_known_beforehand() {
        let s = server().await;
        // The service did not mention scopes, so it gave what was asked for.
        sign_in(&s, "good").await;
        assert!(s.account.require("write", "create playlists").await.is_ok());
        // This time it says that it gave less.
        sign_in(&s, "no-refresh").await;
        assert!(s.account.require("read", "read playlists").await.is_ok());
        assert_eq!(s.account.known_scopes().await.unwrap(), ["read"]);
        let err = s.account.require("write", "create playlists").await.unwrap_err().to_string();
        assert!(err.contains("may not create playlists") && err.contains("“write”"), "{err}");
        assert!(!s.account.is_ended(), "the rest still works");
        // A session from before this was kept: let the service decide.
        s.account.session.lock().await.as_mut().unwrap().scopes = None;
        assert!(s.account.require("write", "create playlists").await.is_ok());
    }
}
