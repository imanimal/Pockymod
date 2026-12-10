//! Signing in with a Nexus Mods account: OAuth 2.0 with PKCE, as modding.wiki's OAuth guide describes it for public
//! apps like mod managers. The browser shows Nexus's approval page, Nexus sends the browser back to a one-time
//! listener on 127.0.0.1, and the app trades the code for tokens. There is no client secret.
//!
//! The client ID, the endpoints and the callback address are constants: nothing at run time (an environment
//! variable, a setting, a file) can change where codes and tokens go. Codes and refresh tokens travel only through
//! `AuthClient`, which talks to Nexus's token and revoke endpoints over HTTPS and follows no redirects.
//! Who is signed in, and whether they have Premium, is never read out of a token: the API is asked (`validate`).
//! UNVERIFIED: not yet run against the live service. Nexus issues the client ID on registration.

use crate::credentials::Secret;
use crate::error::{Error, Result};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const AUTHORIZE_URL: &str = "https://users.nexusmods.com/oauth/authorize";
const TOKEN_URL: &str = "https://users.nexusmods.com/oauth/token";
const REVOKE_URL: &str = "https://users.nexusmods.com/oauth/revoke";
/// The client ID Nexus issues on registration. Empty until then, and signing in is not offered.
const CLIENT_ID: &str = "";
/// The callback listener's port. Nexus registers the whole address, so it never changes.
pub const CALLBACK_PORT: u16 = 41477;
const CALLBACK_PATH: &str = "/callback";
/// How long the approval page may take before the attempt gives up.
pub const GIVE_UP: Duration = Duration::from_secs(10 * 60);

/// The address Nexus sends the browser back to.
pub fn redirect_uri() -> String { format!("http://127.0.0.1:{CALLBACK_PORT}{CALLBACK_PATH}") }

fn b64(b: &[u8]) -> String { base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b) }

/// URL-safe text from `bytes` random bytes.
fn random(bytes: usize) -> Result<String> {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).map_err(|e| Error::Invalid(format!("Couldn't start sign-in: {e}")))?;
    Ok(b64(&b))
}

/// PKCE: the verifier stays in the app, the challenge goes out with the approval page.
pub struct Pkce { pub verifier: String, pub challenge: String }

impl Pkce {
    /// A 64-character verifier (the spec asks for 43 to 128).
    pub fn new() -> Result<Pkce> { Ok(Pkce::from_verifier(random(48)?)) }
    pub fn from_verifier(verifier: String) -> Pkce {
        let challenge = b64(&Sha256::digest(verifier.as_bytes()));
        Pkce { verifier, challenge }
    }
}

/// The `state` that ties the browser's return to this attempt.
pub fn new_state() -> Result<String> { random(24) }

fn authorize_url(client_id: &str, redirect: &str, state: &str, challenge: &str) -> String {
    let mut u = url::Url::parse(AUTHORIZE_URL).expect("a valid constant");
    u.query_pairs_mut()
        .append_pair("client_id", client_id).append_pair("response_type", "code").append_pair("scope", "")
        .append_pair("redirect_uri", redirect).append_pair("state", state)
        .append_pair("code_challenge_method", "S256").append_pair("code_challenge", challenge);
    u.into()
}

/// The one-time listener the browser comes back to.
pub struct Callback { listener: TcpListener, pub port: u16 }

impl Callback {
    /// Listen on the registered callback address.
    pub async fn listen() -> Result<Callback> { Callback::bind(CALLBACK_PORT).await }

    async fn bind(port: u16) -> Result<Callback> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| match e.kind() {
            std::io::ErrorKind::AddrInUse => Error::Invalid(format!("Another program is using port {port}, which signing in needs. Close it and try again")),
            _ => Error::Io(e),
        })?;
        let port = listener.local_addr()?.port();
        Ok(Callback { listener, port })
    }

    /// Wait for the browser to come back with this attempt's `state`, answer it with a short page, and return the
    /// code. Anything else (a favicon request, a tab left from an older attempt) is answered and ignored.
    pub async fn code(self, state: &str) -> Result<Secret> {
        loop {
            let (mut sock, _) = self.listener.accept().await?;
            let Ok(Ok(target)) = tokio::time::timeout(Duration::from_secs(5), request_target(&mut sock)).await else { continue };
            let Ok(u) = url::Url::parse(&format!("http://127.0.0.1{target}")) else { continue };
            if u.path() != CALLBACK_PATH { respond(&mut sock, "404 Not Found", "Nothing here.").await; continue; }
            let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
            if q.get("state").map(String::as_str) != Some(state) {
                respond(&mut sock, "400 Bad Request", "This sign-in has expired. Start again from Pockymod.").await;
                continue;
            }
            if let Some(code) = q.get("code").filter(|c| !c.is_empty()) {
                respond(&mut sock, "200 OK", "You're signed in. Close this tab and go back to Pockymod.").await;
                return Ok(Secret::new(code.clone()));
            }
            respond(&mut sock, "200 OK", "Sign-in didn't finish. Go back to Pockymod to try again.").await;
            return Err(match q.get("error").map(String::as_str) {
                Some("access_denied") => Error::Cancelled,
                other => Error::Invalid(format!("Nexus sign-in failed: {}", q.get("error_description").map(String::as_str).or(other).unwrap_or("no reason given"))),
            });
        }
    }
}

/// The path and query of an HTTP GET.
async fn request_target(sock: &mut TcpStream) -> std::io::Result<String> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
        let n = sock.read(&mut chunk).await?;
        if n == 0 { break; }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    let line = head.lines().next().unwrap_or("");
    Ok(line.strip_prefix("GET ").and_then(|l| l.split(' ').next()).unwrap_or("").to_string())
}

async fn respond(sock: &mut TcpStream, status: &str, text: &str) {
    let body = format!("<!doctype html><meta charset=utf-8><title>Pockymod</title>\
        <body style=\"background:#111;color:#eee;font:16px system-ui,sans-serif;padding:3em\"><p>{text}</p></body>");
    let msg = format!("HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = sock.write_all(msg.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// What Nexus hands back: an access token for API requests and a refresh token for the next one.
#[derive(Clone, Debug)]
pub struct Tokens { pub access: Secret, pub refresh: Option<Secret>, pub expires_at: i64 }

impl Tokens {
    /// A saved sign-in at start: only the refresh token is kept, so the first request fetches an access token.
    pub fn from_refresh(refresh: Secret) -> Tokens { Tokens { access: Secret::new(String::new()), refresh: Some(refresh), expires_at: 0 } }
    /// True when the access token runs out within a minute.
    pub fn expiring(&self, now: i64) -> bool { self.expires_at - 60 <= now }
}

#[derive(serde::Deserialize)]
struct TokenResponse { access_token: String, refresh_token: Option<String>, expires_in: Option<i64> }

/// The only HTTP client that carries sign-in codes and refresh tokens. It posts to Nexus's token and revoke
/// endpoints and nowhere else: HTTPS only, no redirects (a 3xx comes back as an error, and the form is not sent on),
/// no cookies, and none of the app's other requests go through it.
pub struct AuthClient { http: reqwest::Client, client_id: String, token_url: String, revoke_url: String }

impl AuthClient {
    /// None while Nexus hasn't issued the app's client ID.
    pub fn new() -> Result<Option<AuthClient>> {
        if CLIENT_ID.is_empty() { return Ok(None); }
        Ok(Some(AuthClient { http: Self::http(true)?, client_id: CLIENT_ID.into(), token_url: TOKEN_URL.into(), revoke_url: REVOKE_URL.into() }))
    }

    fn http(https_only: bool) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .user_agent(format!("{}/{} ({})", crate::APP_NAME, crate::APP_VERSION, std::env::consts::OS))
            .redirect(reqwest::redirect::Policy::none())
            .https_only(https_only)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::Network(e.to_string()))
    }

    /// Against a local stand-in for the token endpoint.
    #[cfg(test)]
    pub(crate) fn for_test(token_url: &str) -> AuthClient {
        AuthClient { http: Self::http(false).unwrap(), client_id: "pockymod".into(), token_url: token_url.into(), revoke_url: token_url.into() }
    }

    /// Nexus's approval page for this attempt.
    pub fn authorize_url(&self, state: &str, challenge: &str) -> String { authorize_url(&self.client_id, &redirect_uri(), state, challenge) }

    /// Trade the code from the callback for tokens.
    pub async fn exchange(&self, code: &Secret, verifier: &str) -> Result<Tokens> {
        let redirect = redirect_uri();
        self.post_token(&[("grant_type", "authorization_code"), ("client_id", &self.client_id), ("code", code.expose()),
            ("code_verifier", verifier), ("redirect_uri", &redirect), ("scope", "")]).await
    }

    /// A new access token. When Nexus doesn't send a new refresh token, the old one stays in use.
    pub async fn refresh(&self, refresh: &Secret) -> Result<Tokens> {
        let mut t = self.post_token(&[("grant_type", "refresh_token"), ("client_id", &self.client_id), ("refresh_token", refresh.expose())]).await?;
        if t.refresh.is_none() { t.refresh = Some(refresh.clone()); }
        Ok(t)
    }

    /// `SignedOut` only when Nexus itself says the code or refresh token is no good. A dropped connection, a
    /// timeout, a 5xx or a redirect is some other error, and the sign-in stays as it was.
    async fn post_token(&self, form: &[(&str, &str)]) -> Result<Tokens> {
        let resp = self.http.post(&self.token_url).form(form).send().await?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            let r: TokenResponse = resp.json().await.map_err(|e| Error::Decode(e.to_string()))?;
            if r.access_token.is_empty() { return Err(Error::Decode("no access token".into())); }
            return Ok(Tokens { access: Secret::new(r.access_token), refresh: r.refresh_token.filter(|t| !t.is_empty()).map(Secret::new),
                expires_at: chrono::Utc::now().timestamp() + r.expires_in.unwrap_or(3600) });
        }
        if (300..400).contains(&status) { return Err(Error::Http { status, message: "Nexus's sign-in service sent the app somewhere else, so nothing was sent on".into() }); }
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let error = body.get("error").and_then(|v| v.as_str()).unwrap_or("");
        // RFC 6749: a code or refresh token that is no good is a 400 with invalid_grant
        if status == 401 || (status == 400 && error == "invalid_grant") { return Err(Error::SignedOut); }
        let message = body.get("error_description").and_then(|v| v.as_str()).unwrap_or(error);
        Err(Error::Http { status, message: if message.is_empty() { "Sign-in failed".into() } else { message.to_string() } })
    }

    /// Tell Nexus the sign-in is over. Best effort: signing out here doesn't wait on it.
    pub async fn revoke(&self, token: &Secret) {
        let _ = self.http.post(&self.revoke_url).form(&[("client_id", self.client_id.as_str()), ("token", token.expose())]).send().await;
    }
}

/// A server that answers one request with `reply` and hands back what it was sent, headers and body.
#[cfg(test)]
pub(crate) async fn answer_once(reply: &'static str, status: &str) -> (String, tokio::task::JoinHandle<String>) {
    let status = status.to_owned();
    let l = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://127.0.0.1:{}/oauth/token", l.local_addr().unwrap().port());
    let task = tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        // headers, then as much body as Content-Length says
        loop {
            let n = s.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(i) = text.find("\r\n\r\n") {
                let len: usize = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
                if buf.len() >= i + 4 + len || n == 0 { break; }
            }
        }
        let msg = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
        s.write_all(msg.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&buf).to_string()
    });
    (url, task)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_is_the_sha256_of_the_verifier() {
        // the challenge as Python's hashlib and base64.urlsafe_b64encode work it out
        let p = Pkce::from_verifier("dBjftJeZ4CVP-mJ3NXRm6r3ZsTFbOXz-KiEO7pi8aWM".into());
        assert_eq!(p.challenge, "jNjZ31f8x2z3Khw8q4i4ODzDTuG7Qtg4Tjc1s8DzJwg");
        let fresh = Pkce::new().unwrap();
        assert_eq!(fresh.verifier.len(), 64);
        assert!(fresh.verifier.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn authorize_url_carries_the_pkce_challenge() {
        let u = url::Url::parse(&AuthClient::for_test("http://127.0.0.1:9/").authorize_url("st8", "chal")).unwrap();
        let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
        assert_eq!((u.scheme(), u.host_str(), u.path()), ("https", Some("users.nexusmods.com"), "/oauth/authorize"));
        assert_eq!(q["client_id"], "pockymod");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:41477/callback");
        assert_eq!((q["code_challenge_method"].as_str(), q["code_challenge"].as_str(), q["state"].as_str()), ("S256", "chal", "st8"));
    }

    async fn get(port: u16, path: &str) -> (u16, String) {
        let r = reqwest::get(format!("http://127.0.0.1:{port}{path}")).await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    #[tokio::test]
    async fn callback_ignores_other_states_and_returns_the_code() {
        let cb = Callback::bind(0).await.unwrap();
        let port = cb.port;
        let wait = tokio::spawn(async move { cb.code("right").await });
        assert_eq!(get(port, "/favicon.ico").await.0, 404);
        let (status, page) = get(port, "/callback?code=old&state=wrong").await;
        assert!(status == 400 && page.contains("expired"));
        let (status, page) = get(port, "/callback?code=abc&state=right").await;
        assert!(status == 200 && page.contains("signed in"));
        assert_eq!(wait.await.unwrap().unwrap().expose(), "abc");
    }

    #[tokio::test]
    async fn callback_reports_a_refusal() {
        let cb = Callback::bind(0).await.unwrap();
        let port = cb.port;
        let wait = tokio::spawn(async move { cb.code("s").await });
        get(port, "/callback?error=access_denied&state=s").await;
        assert!(matches!(wait.await.unwrap(), Err(Error::Cancelled)));
    }

    #[tokio::test]
    async fn exchange_sends_the_verifier_and_reads_the_tokens() {
        let (url, server) = answer_once(r#"{"access_token":"acc","refresh_token":"ref","expires_in":21600,"token_type":"Bearer"}"#, "200 OK").await;
        let t = AuthClient::for_test(&url).exchange(&Secret::new("the-code"), "the-verifier").await.unwrap();
        let sent = server.await.unwrap();
        for part in ["grant_type=authorization_code", "client_id=pockymod", "code=the-code", "code_verifier=the-verifier", "redirect_uri=http%3A%2F%2F127.0.0.1%3A41477%2Fcallback"] {
            assert!(sent.contains(part), "{part} missing from {sent}");
        }
        assert_eq!((t.access.expose(), t.refresh.unwrap().expose()), ("acc", "ref"));
        assert!(t.expires_at > chrono::Utc::now().timestamp() + 21000);
    }

    #[tokio::test]
    async fn refresh_keeps_the_old_refresh_token_and_spots_a_dead_one() {
        let (url, _) = answer_once(r#"{"access_token":"acc2","expires_in":60}"#, "200 OK").await;
        let t = AuthClient::for_test(&url).refresh(&Secret::new("ref")).await.unwrap();
        assert_eq!(t.refresh.unwrap().expose(), "ref");
        let (url, _) = answer_once(r#"{"error":"invalid_grant"}"#, "400 Bad Request").await;
        assert!(matches!(AuthClient::for_test(&url).refresh(&Secret::new("ref")).await, Err(Error::SignedOut)));
    }

    #[tokio::test]
    async fn trouble_at_nexus_is_not_a_dead_sign_in() {
        // a server error
        let (url, _) = answer_once("<html>Bad gateway</html>", "502 Bad Gateway").await;
        let e = AuthClient::for_test(&url).refresh(&Secret::new("ref")).await.unwrap_err();
        assert!(matches!(e, Error::Http { status: 502, .. }) && e.is_temporary(), "{e:?}");
        // nothing listening
        let gone = { let l = TcpListener::bind(("127.0.0.1", 0)).await.unwrap(); format!("http://127.0.0.1:{}/oauth/token", l.local_addr().unwrap().port()) };
        let e = AuthClient::for_test(&gone).refresh(&Secret::new("ref")).await.unwrap_err();
        assert!(matches!(e, Error::Network(_)) && e.is_temporary(), "{e:?}");
        // a 200 that isn't a token answer
        let (url, _) = answer_once("<html>Just a moment</html>", "200 OK").await;
        assert!(matches!(AuthClient::for_test(&url).refresh(&Secret::new("ref")).await, Err(Error::Decode(_))));
    }

    #[tokio::test]
    async fn a_redirect_is_refused_and_the_refresh_token_goes_nowhere_else() {
        let elsewhere = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let there = format!("http://127.0.0.1:{}/steal", elsewhere.local_addr().unwrap().port());
        // 307 and 308 would repeat the POST, form and all
        for code in ["307 Temporary Redirect", "308 Permanent Redirect", "302 Found"] {
            let (url, _) = answer_once("", &format!("{code}\r\nLocation: {there}")).await;
            let e = AuthClient::for_test(&url).refresh(&Secret::new("ref")).await.unwrap_err();
            assert!(matches!(e, Error::Http { status: 300..=399, .. }), "{e:?}");
        }
        assert!(tokio::time::timeout(Duration::from_millis(300), elsewhere.accept()).await.is_err(), "the redirect was followed");
    }

    #[test]
    fn the_real_client_is_https_only() {
        let c = AuthClient { http: AuthClient::http(true).unwrap(), client_id: "x".into(), token_url: "http://127.0.0.1:9/".into(), revoke_url: String::new() };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert!(matches!(rt.block_on(c.refresh(&Secret::new("ref"))), Err(Error::Network(_))));
        for u in [AUTHORIZE_URL, TOKEN_URL, REVOKE_URL] { assert!(u.starts_with("https://users.nexusmods.com/oauth/")); }
    }
}
