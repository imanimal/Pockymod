//! HTTP client for the Nexus API: v2 GraphQL for browsing, v1 REST for account, files and download links, v3 for
//! uploads. Every request carries `Application-Name` and `Application-Version`. Requests for an account carry the
//! sign-in's access token (`Authorization: Bearer`), and nothing else proves an account.
//!
//! Where the token can go is fixed: `api` is the only client that carries it, it is only pointed at
//! api.nexusmods.com, and it follows no redirects. Every request that carries it goes through `send`, uploads
//! included. Refresh tokens go through `oauth::AuthClient` alone.
//! A request is never retried automatically: a 429 stops all requests until the reset.

use super::oauth::{AuthClient, Tokens};
use super::ratelimit::{Gate, RateDisplay, RateLimit};
use crate::credentials::Secret;
use crate::error::{Error, Result};
use chrono::Utc;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex, RwLock};

/// The one host the access token is sent to.
const API: &str = "https://api.nexusmods.com";

pub type RateObserver = Arc<dyn Fn(RateDisplay) + Send + Sync>;
/// Called with new tokens after a refresh, or None when Nexus has ended the sign-in. The app saves the refresh
/// token, or forgets the account, from here.
pub type TokenSaver = Arc<dyn Fn(Option<&Tokens>) + Send + Sync>;

pub struct NexusClient {
    /// Requests to the Nexus API. The only client that carries the access token: HTTPS only, no redirects.
    api: reqwest::Client,
    /// Requests that carry no credentials (the app's own update check, upload parts to their presigned addresses).
    http: reqwest::Client,
    /// For file downloads: no limit on the whole transfer (a big file on a free account takes many minutes),
    /// only on a stalled connection. Carries no credentials either.
    dl: reqwest::Client,
    /// None while Nexus hasn't issued the app's client ID.
    oauth: Option<AuthClient>,
    sign_in: RwLock<Option<Tokens>>,
    /// Held while an access token is refreshed: a refresh token may only work once.
    refreshing: tokio::sync::Mutex<()>,
    saver: RwLock<Option<TokenSaver>>,
    rate: Mutex<RateLimit>,
    observer: RwLock<Option<RateObserver>>,
    v1_base: String,
    v2_url: String,
    v3_base: String,
}

/// Whose request it is, which decides whether the access token goes with it.
#[derive(Clone, Copy, PartialEq)]
enum As {
    /// The signed-in account. Signed out, the request isn't sent.
    Account,
    /// The account when signed in, and anyone otherwise (browsing).
    Either,
    /// Nobody: the access token is never sent.
    Nobody,
}

/// Response headers kept for the live probe (names and the rate-limit values; nothing identifying).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct HeaderSnapshot {
    pub status: u16,
    pub names: Vec<String>,
    pub rate_limit: Vec<(String, String)>,
}

impl NexusClient {
    pub fn new() -> Result<Self> { Self::build(true, AuthClient::new()?, API) }

    /// Against local stand-ins for the API and the token endpoint.
    #[cfg(test)]
    pub(crate) fn for_test(api: &str, token_url: Option<&str>) -> Self { Self::build(false, token_url.map(AuthClient::for_test), api).unwrap() }

    fn build(https_only: bool, oauth: Option<AuthClient>, host: &str) -> Result<Self> {
        let mut h = HeaderMap::new();
        h.insert("Application-Name", HeaderValue::from_static(crate::APP_NAME));
        h.insert("Application-Version", HeaderValue::from_static(crate::APP_VERSION));
        // the same name as Application-Name, so Nexus sees one app
        let ua = format!("{}/{} ({})", crate::APP_NAME, crate::APP_VERSION, std::env::consts::OS);
        let net = |e: reqwest::Error| Error::Network(e.to_string());
        let api = reqwest::Client::builder()
            .user_agent(ua.clone())
            .default_headers(h.clone())
            .redirect(reqwest::redirect::Policy::none())
            .https_only(https_only)
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(60))
            .build().map_err(net)?;
        let http = reqwest::Client::builder()
            .user_agent(ua.clone())
            .default_headers(h.clone())
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(60))
            .build().map_err(net)?;
        let dl = reqwest::Client::builder()
            .user_agent(ua)
            .default_headers(h)
            .connect_timeout(std::time::Duration::from_secs(20))
            .read_timeout(std::time::Duration::from_secs(60))
            .build().map_err(net)?;
        Ok(NexusClient {
            api, http, dl, oauth, sign_in: RwLock::new(None), refreshing: Default::default(), saver: RwLock::new(None),
            rate: Mutex::new(RateLimit::default()), observer: RwLock::new(None),
            v1_base: format!("{host}/v1"), v2_url: format!("{host}/v2/graphql"), v3_base: format!("{host}/v3"),
        })
    }

    /// The sign-in endpoints, or None while signing in isn't available.
    pub fn oauth(&self) -> Option<&AuthClient> { self.oauth.as_ref() }
    pub fn set_sign_in(&self, tokens: Option<Tokens>) { *self.sign_in.write().unwrap() = tokens; }
    pub fn sign_in(&self) -> Option<Tokens> { self.sign_in.read().unwrap().clone() }
    pub fn signed_in(&self) -> bool { self.sign_in.read().unwrap().is_some() }
    pub fn set_token_saver(&self, f: TokenSaver) { *self.saver.write().unwrap() = Some(f); }
    /// For requests that prove nothing about the account. It never carries the access token.
    pub fn http(&self) -> &reqwest::Client { &self.http }
    /// The client for downloading files (no overall time limit, no credentials).
    pub fn download_http(&self) -> &reqwest::Client { &self.dl }

    /// Called after every response with the new rate-limit state (the UI's LCD listens to this).
    pub fn set_observer(&self, f: RateObserver) { *self.observer.write().unwrap() = Some(f); }

    pub fn rate_limit(&self) -> RateDisplay { self.rate.lock().unwrap().display(Utc::now()) }

    async fn send(&self, req: reqwest::RequestBuilder, who: As) -> Result<(reqwest::Response, HeaderSnapshot)> {
        // slow down early, stop when out of budget; never queue a blind retry
        let gate = self.rate.lock().unwrap().gate(Utc::now());
        match gate {
            Gate::Go => {}
            Gate::Wait(d) => tokio::time::sleep(d).await,
            Gate::Stop(until) => return Err(Error::Throttled { until: until.format("%H:%M UTC").to_string() }),
        }
        let token = if who == As::Nobody { None } else { self.access_token().await? };
        let req = match (&token, who) {
            (Some(t), _) => req.bearer_auth(t.expose()),
            (None, As::Account) => return Err(Error::NotSignedIn),
            (None, _) => req,
        };
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let snap = snapshot(status, resp.headers());
        let display = {
            let mut r = self.rate.lock().unwrap();
            r.observe(status, |n| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_owned), Utc::now());
            r.display(Utc::now())
        };
        if let Some(obs) = self.observer.read().unwrap().clone() { obs(display.clone()); }
        match status {
            200..=299 => Ok((resp, snap)),
            // not followed: the token was sent to api.nexusmods.com and goes no further
            300..=399 => Err(Error::Http { status, message: "Nexus sent the request somewhere else, and the app didn't follow".into() }),
            429 => Err(Error::Throttled { until: display.throttled_until.map(|t| t.format("%H:%M UTC").to_string()).unwrap_or_else(|| "the next hour".into()) }),
            401 => match token {
                // Nexus no longer takes this access token: the next request asks for a new one with the refresh token
                Some(t) => { self.retire(&t); Err(Error::SignedOut) }
                None => Err(Error::NotSignedIn),
            },
            403 => {
                let msg = message_of(resp).await;
                // UNVERIFIED: v1 answers 403 with a Premium message when a free account asks for a download link
                if msg.to_lowercase().contains("premium") { Err(Error::NeedsPremium) } else { Err(Error::Http { status, message: msg }) }
            }
            _ => Err(Error::Http { status, message: message_of(resp).await }),
        }
    }

    /// Mark this access token as used up, unless a newer one has taken its place.
    fn retire(&self, access: &Secret) {
        if let Some(t) = self.sign_in.write().unwrap().as_mut().filter(|t| t.access == *access) { t.expires_at = 0; }
    }

    /// The access token that proves the account, refreshed first when it is about to run out. None when signed out.
    /// The sign-in only ends here when Nexus says the refresh token is no good; when Nexus can't be reached the
    /// error goes to the caller and the next request tries again.
    async fn access_token(&self) -> Result<Option<Secret>> {
        let now = Utc::now().timestamp();
        match self.sign_in() {
            None => return Ok(None),
            Some(t) if !t.expiring(now) => return Ok(Some(t.access)),
            Some(_) => {}
        }
        let _one = self.refreshing.lock().await;
        // another request may have refreshed it while this one waited
        let t = match self.sign_in() {
            None => return Ok(None),
            Some(t) if !t.expiring(now) => return Ok(Some(t.access)),
            Some(t) => t,
        };
        let saver = self.saver.read().unwrap().clone();
        let fresh = match (t.refresh.as_ref(), self.oauth.as_ref()) {
            (Some(r), Some(oauth)) => oauth.refresh(r).await,
            _ => Err(Error::SignedOut),
        };
        match fresh {
            Ok(fresh) => {
                self.set_sign_in(Some(fresh.clone()));
                if let Some(s) = saver { s(Some(&fresh)); }
                Ok(Some(fresh.access))
            }
            Err(Error::SignedOut) => {
                self.set_sign_in(None);
                if let Some(s) = saver { s(None); }
                Err(Error::SignedOut)
            }
            Err(e) => Err(e),
        }
    }

    /// A GraphQL v2 call. The access token is sent when signed in; browsing works without it (verified live, see
    /// docs/nexus/live-probe.md).
    pub async fn graphql<T: DeserializeOwned>(&self, query: &str, variables: Value) -> Result<T> {
        let (v, _) = self.graphql_raw(query, variables).await?;
        serde_json::from_value(v).map_err(|e| Error::Decode(e.to_string()))
    }

    /// The `data` object as JSON, plus the response headers.
    pub async fn graphql_raw(&self, query: &str, variables: Value) -> Result<(Value, HeaderSnapshot)> {
        let req = self.api.post(&self.v2_url).json(&serde_json::json!({ "query": query, "variables": variables }));
        let (resp, snap) = self.send(req, As::Either).await?;
        let body: GqlResponse = resp.json().await?;
        if let Some(errs) = body.errors.filter(|e| !e.is_empty()) {
            return Err(Error::GraphQl(errs.into_iter().map(|e| e.message).collect::<Vec<_>>().join("; ")));
        }
        Ok((body.data.unwrap_or(Value::Null), snap))
    }

    pub async fn v1_get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let (resp, _) = self.send(self.api.get(format!("{}{}", self.v1_base, path)), As::Account).await?;
        resp.json().await.map_err(Error::from)
    }

    pub async fn v1_post<T: DeserializeOwned>(&self, path: &str, form: &[(&str, &str)]) -> Result<T> {
        let (resp, _) = self.send(self.api.post(format!("{}{}", self.v1_base, path)).form(form), As::Account).await?;
        resp.json().await.map_err(Error::from)
    }

    pub async fn v1_delete<T: DeserializeOwned>(&self, path: &str, form: &[(&str, &str)]) -> Result<T> {
        let (resp, _) = self.send(self.api.delete(format!("{}{}", self.v1_base, path)).form(form), As::Account).await?;
        resp.json().await.map_err(Error::from)
    }

    /// A v3 read that carries no credentials, for what v3 answers to anyone.
    pub async fn v3_open(&self, path: &str) -> Result<Value> {
        let req = self.api.get(format!("{}{}", self.v3_base, path)).header("Accept", "application/json");
        let (resp, _) = self.send(req, As::Nobody).await?;
        resp.json().await.map_err(Error::from)
    }

    /// A v3 request as the signed-in account (the Upload API). It goes through the same gate as every other call
    /// and its answers mean the same: a 401 retires the access token, a 3xx isn't followed. An empty answer reads
    /// as null.
    /// UNVERIFIED: that v3 takes a sign-in's access token for uploads as it does for v1 and v2.
    pub async fn v3(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut req = self.api.request(method, format!("{}{}", self.v3_base, path)).header("Accept", "application/json");
        if let Some(b) = body { req = req.json(b); }
        let (resp, _) = self.send(req, As::Account).await?;
        let text = resp.text().await?;
        if text.trim().is_empty() { return Ok(Value::Null); }
        serde_json::from_str(&text).map_err(|e| Error::Decode(e.to_string()))
    }
}

#[derive(Deserialize)]
struct GqlResponse {
    data: Option<Value>,
    errors: Option<Vec<GqlError>>,
}
#[derive(Deserialize)]
struct GqlError { message: String }

fn snapshot(status: u16, h: &HeaderMap) -> HeaderSnapshot {
    let mut names: Vec<String> = h.keys().map(|k| k.as_str().to_owned()).filter(|n| n != "set-cookie").collect();
    names.sort();
    names.dedup();
    let rate_limit = h.iter()
        .filter(|(k, _)| k.as_str().starts_with("x-rl-") || k.as_str() == "retry-after")
        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
        .collect();
    HeaderSnapshot { status, names, rate_limit }
}

async fn message_of(resp: reqwest::Response) -> String {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if let Some(m) = serde_json::from_str::<Value>(&text).ok().and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_owned)) { return m; }
    // an error page (Cloudflare, maintenance) or nothing at all: no use showing its markup
    if text.trim().is_empty() || text.trim_start().starts_with('<') {
        return if status.is_server_error() { "Nexus is having trouble right now. Try again in a few minutes".into() }
            else if status.as_u16() == 404 { "Not found on Nexus. It may have been removed or hidden".into() }
            else { status.canonical_reason().unwrap_or("No answer").into() };
    }
    text.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nexus::oauth::answer_once;

    fn saved(c: &NexusClient) -> Arc<Mutex<Vec<Option<String>>>> {
        let log: Arc<Mutex<Vec<Option<String>>>> = Default::default();
        let l = log.clone();
        c.set_token_saver(Arc::new(move |t| l.lock().unwrap().push(t.and_then(|t| t.refresh.as_ref()).map(|r| r.expose().to_owned()))));
        log
    }

    fn live_tokens(access: &str) -> Tokens {
        Tokens { access: Secret::new(access), refresh: Some(Secret::new("refresh-secret")), expires_at: Utc::now().timestamp() + 3600 }
    }

    async fn token(c: &NexusClient) -> Result<Option<String>> { Ok(c.access_token().await?.map(|t| t.expose().to_owned())) }

    #[tokio::test]
    async fn a_saved_sign_in_gets_its_access_token_once() {
        let (url, _) = answer_once(r#"{"access_token":"acc2","refresh_token":"ref2","expires_in":3600}"#, "200 OK").await;
        let c = NexusClient::for_test("http://127.0.0.1:9", Some(&url));
        let log = saved(&c);
        c.set_sign_in(Some(Tokens::from_refresh(Secret::new("ref"))));
        assert_eq!(token(&c).await.unwrap().as_deref(), Some("acc2"));
        // the new token lasts an hour, so this one doesn't go to the endpoint (it only answers once)
        assert_eq!(token(&c).await.unwrap().as_deref(), Some("acc2"));
        assert_eq!(*log.lock().unwrap(), vec![Some("ref2".to_string())]);
    }

    #[tokio::test]
    async fn a_dead_refresh_token_signs_out() {
        let (url, _) = answer_once(r#"{"error":"invalid_grant"}"#, "400 Bad Request").await;
        let c = NexusClient::for_test("http://127.0.0.1:9", Some(&url));
        let log = saved(&c);
        c.set_sign_in(Some(Tokens::from_refresh(Secret::new("ref"))));
        assert!(matches!(token(&c).await, Err(Error::SignedOut)));
        assert!(!c.signed_in());
        assert_eq!(*log.lock().unwrap(), vec![None]);
    }

    #[tokio::test]
    async fn trouble_refreshing_keeps_the_sign_in() {
        let (url, _) = answer_once("down", "503 Service Unavailable").await;
        let c = NexusClient::for_test("http://127.0.0.1:9", Some(&url));
        let log = saved(&c);
        c.set_sign_in(Some(Tokens::from_refresh(Secret::new("ref"))));
        let e = token(&c).await.unwrap_err();
        assert!(e.is_temporary() && !matches!(e, Error::SignedOut), "{e:?}");
        assert!(c.signed_in());
        assert!(log.lock().unwrap().is_empty(), "nothing saved or cleared");
    }

    #[tokio::test]
    async fn signed_out_sends_no_credentials_and_account_calls_stop_early() {
        let c = NexusClient::for_test("http://127.0.0.1:9", None);
        assert_eq!(token(&c).await.unwrap(), None);
        assert!(matches!(c.validate().await, Err(Error::NotSignedIn)));
        assert!(matches!(c.v3(reqwest::Method::GET, "/mods/1/files", None).await, Err(Error::NotSignedIn)));
    }

    #[tokio::test]
    async fn an_upload_call_that_gets_a_401_retires_the_access_token_too() {
        let (url, server) = answer_once(r#"{"message":"Unauthorized"}"#, "401 Unauthorized").await;
        let c = NexusClient::for_test(url.trim_end_matches("/oauth/token"), None);
        c.set_sign_in(Some(live_tokens("acc")));
        assert!(matches!(c.v3(reqwest::Method::GET, "/mods/1/files", None).await, Err(Error::SignedOut)));
        assert!(server.await.unwrap().to_lowercase().contains("authorization: bearer acc"));
        assert!(c.signed_in() && c.sign_in().unwrap().expiring(Utc::now().timestamp()));
    }

    #[tokio::test]
    async fn an_open_v3_read_never_carries_the_token() {
        let (url, server) = answer_once(r#"{"data":{}}"#, "200 OK").await;
        let c = NexusClient::for_test(url.trim_end_matches("/oauth/token"), None);
        c.set_sign_in(Some(live_tokens("tok-secret")));
        c.v3_open("/games/cyberpunk2077/mods/1").await.unwrap();
        let sent = server.await.unwrap().to_lowercase();
        assert!(!sent.contains("authorization") && !sent.contains("tok-secret"), "{sent}");
    }

    #[tokio::test]
    async fn the_access_token_goes_out_as_a_bearer_and_nothing_else() {
        let (url, server) = answer_once(r#"{"user_id":7,"name":"vee","is_premium":true}"#, "200 OK").await;
        let c = NexusClient::for_test(url.trim_end_matches("/oauth/token"), None);
        c.set_sign_in(Some(live_tokens("acc")));
        let u = c.validate().await.unwrap();
        assert!(u.user_id == 7 && u.is_premium);
        let sent = server.await.unwrap().to_lowercase();
        assert!(sent.starts_with("get /v1/users/validate.json") && sent.contains("authorization: bearer acc"), "{sent}");
        assert!(!sent.contains("apikey") && !sent.contains("refresh-secret"), "{sent}");
    }

    #[tokio::test]
    async fn a_redirect_from_the_api_is_not_followed() {
        let elsewhere = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let there = format!("http://127.0.0.1:{}/v1/users/validate.json", elsewhere.local_addr().unwrap().port());
        let (url, _) = answer_once("", &format!("307 Temporary Redirect\r\nLocation: {there}")).await;
        let c = NexusClient::for_test(url.trim_end_matches("/oauth/token"), None);
        c.set_sign_in(Some(live_tokens("acc")));
        let e = c.validate().await.unwrap_err();
        assert!(matches!(e, Error::Http { status: 307, .. }), "{e:?}");
        assert!(tokio::time::timeout(std::time::Duration::from_millis(300), elsewhere.accept()).await.is_err(), "the redirect was followed");
        // and it says nothing about the sign-in
        assert!(c.signed_in() && !c.sign_in().unwrap().expiring(Utc::now().timestamp()));
    }

    #[tokio::test]
    async fn a_401_retires_the_access_token_but_not_the_sign_in() {
        let (url, _) = answer_once(r#"{"message":"Unauthorized"}"#, "401 Unauthorized").await;
        let c = NexusClient::for_test(url.trim_end_matches("/oauth/token"), None);
        c.set_sign_in(Some(live_tokens("acc")));
        assert!(matches!(c.validate().await, Err(Error::SignedOut)));
        assert!(c.signed_in() && c.sign_in().unwrap().expiring(Utc::now().timestamp()));
    }

    #[tokio::test]
    async fn a_server_error_is_temporary() {
        let (url, _) = answer_once("<html>oops</html>", "503 Service Unavailable").await;
        let c = NexusClient::for_test(url.trim_end_matches("/oauth/token"), None);
        c.set_sign_in(Some(live_tokens("acc")));
        let e = c.validate().await.unwrap_err();
        assert!(e.is_temporary(), "{e:?}");
        assert!(c.signed_in() && !c.sign_in().unwrap().expiring(Utc::now().timestamp()));
    }

    #[test]
    fn the_real_client_is_https_only() {
        let c = NexusClient::build(true, None, "http://127.0.0.1:9").unwrap();
        c.set_sign_in(Some(live_tokens("acc")));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert!(matches!(rt.block_on(c.validate()), Err(Error::Network(_))));
    }
}
