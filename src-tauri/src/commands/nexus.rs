//! Account commands: signing in with Nexus, and signing out. The rules for who is signed in and what they are
//! entitled to are in `account.rs`. There is no other way in (no API key).
use crate::account;
use crate::state::AppState;
use pocket_core::nexus::oauth;
use pocket_core::nexus::ratelimit::RateDisplay;
use pocket_core::nexus::rest::NexusUser;
use pocket_core::{Error, Result};
use serde::Serialize;
use tauri::State;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NexusStatus {
    pub signed_in: bool,
    /// The account as Nexus last reported it. None until Nexus has answered, and after an ask that didn't go through.
    pub user: Option<NexusUser>,
    pub rate_limit: RateDisplay,
    /// Nexus has issued the app's client ID, so Sign in with Nexus works.
    pub sign_in_available: bool,
    /// Why the account couldn't be checked just now, when it couldn't.
    pub account_error: Option<String>,
}

fn status(state: &AppState, account_error: Option<String>) -> NexusStatus {
    NexusStatus { signed_in: state.nexus.signed_in(), user: account::user(state), rate_limit: state.nexus.rate_limit(),
        sign_in_available: state.nexus.oauth().is_some(), account_error }
}

/// The refresh token the client holds now goes to Credential Manager, or the entry is removed when it holds none.
fn save_sign_in(state: &AppState) -> Result<()> {
    match state.nexus.sign_in().and_then(|t| t.refresh) { Some(r) => state.sign_in.set(&r), None => state.sign_in.clear() }
}

/// Tell Nexus a refresh token is done with, without waiting for the answer.
fn revoke(state: &AppState, token: pocket_core::credentials::Secret) {
    let nexus = state.nexus.clone();
    tauri::async_runtime::spawn(async move { if let Some(o) = nexus.oauth() { o.revoke(&token).await } });
}

#[tauri::command]
pub async fn nexus_status(app: tauri::AppHandle, state: State<'_, AppState>, refresh: Option<bool>) -> Result<NexusStatus> {
    let mut account_error = None;
    // asked when there is no answer yet, and when the caller wants a fresh one
    if state.nexus.signed_in() && (refresh.unwrap_or(false) || account::user(&state).is_none()) {
        account_error = account::check(&app, &state).await.map(|e| e.to_string());
    }
    Ok(status(&state, account_error))
}

/// Sign in with Nexus: Nexus's approval page opens in the browser, and the app waits for the browser to come back.
/// The refresh token goes to Windows Credential Manager once Nexus has confirmed the account, or once it is clear
/// that Nexus just can't be asked right now.
#[tauri::command]
pub async fn nexus_sign_in(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<NexusStatus> {
    let oauth = state.nexus.oauth().ok_or_else(|| Error::Invalid("Signing in with Nexus isn't available in this build yet".into()))?;
    let (tx, cancelled) = tokio::sync::oneshot::channel();
    // a second click starts over; the first attempt lets go of the port first
    let earlier = state.sign_in_cancel.lock().unwrap().replace(tx);
    if let Some(old) = earlier { let _ = old.send(()); tokio::time::sleep(std::time::Duration::from_millis(200)).await; }
    let pkce = oauth::Pkce::new()?;
    let st = oauth::new_state()?;
    let cb = oauth::Callback::listen().await?;
    crate::commands::extensions::open_in_browser(&oauth.authorize_url(&st, &pkce.challenge))?;
    let code = tokio::select! {
        r = tokio::time::timeout(oauth::GIVE_UP, cb.code(&st)) => r.map_err(|_| Error::Invalid("No answer from Nexus. Try signing in again".into()))??,
        _ = cancelled => return Err(Error::Cancelled),
    };
    let tokens = oauth.exchange(&code, &pkce.verifier).await?;
    let _one = state.account_check.lock().await;
    let previous = state.nexus.sign_in();
    state.nexus.set_sign_in(Some(tokens.clone()));
    // a new sign-in may be another account: nobody is signed in, and nothing is Premium, until Nexus says who it is
    account::forget(&app, &state);
    let account_error = match account::ask(&state).await {
        Ok(u) => { account::set(&app, &state, u); None }
        // Nexus issued the tokens but can't be asked about the account right now: keep the sign-in, assume nothing
        Err(e) if e.is_temporary() => Some(e.to_string()),
        Err(e) => {
            // Nexus won't confirm the new sign-in: drop it, and go back to the one before, if there was one
            if let Some(r) = tokens.refresh { revoke(&state, r); }
            state.nexus.set_sign_in(previous);
            let _ = save_sign_in(&state);
            return Err(match e { Error::SignedOut => Error::Invalid("Nexus didn't accept the new sign-in. Try signing in again".into()), e => e });
        }
    };
    save_sign_in(&state)?;
    if let Some(w) = tauri::Manager::get_webview_window(&app, "main") { let _ = w.unminimize(); let _ = w.set_focus(); }
    Ok(status(&state, account_error))
}

/// Stop waiting for the browser.
#[tauri::command]
pub fn nexus_sign_in_cancel(state: State<'_, AppState>) {
    if let Some(tx) = state.sign_in_cancel.lock().unwrap().take() { let _ = tx.send(()); }
}

/// Sign out: the refresh token leaves Credential Manager and Nexus is told to revoke it.
#[tauri::command]
pub async fn nexus_sign_out(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<NexusStatus> {
    state.sign_in.clear()?;
    if let Some(r) = state.nexus.sign_in().and_then(|t| t.refresh) { revoke(&state, r); }
    account::end_sign_in(&state);
    account::forget(&app, &state);
    Ok(status(&state, None))
}

#[tauri::command]
pub fn rate_limit(state: State<'_, AppState>) -> RateDisplay { state.nexus.rate_limit() }

/// Endorse a mod (or take the endorsement back). Nexus only accepts it from accounts that downloaded the mod.
#[tauri::command]
pub async fn mod_endorse(state: State<'_, AppState>, mod_id: u32, version: String, on: bool) -> Result<()> {
    if !state.nexus.signed_in() { return Err(Error::NotSignedIn); }
    let r = if on { state.nexus.endorse(mod_id, &version).await } else { state.nexus.abstain(mod_id, &version).await };
    r.map(|_| ()).map_err(|e| match e {
        Error::Http { status: 403, .. } => Error::Invalid("Download the mod first, then wait a few minutes to endorse".into()),
        other => other,
    })
}

/// Track a mod on Nexus (its updates show in your Nexus feed), or stop tracking it.
#[tauri::command]
pub async fn mod_track(state: State<'_, AppState>, mod_id: u32, on: bool) -> Result<()> {
    if !state.nexus.signed_in() { return Err(Error::NotSignedIn); }
    if on { state.nexus.track(mod_id).await.map(|_| ()) } else { state.nexus.untrack(mod_id).await.map(|_| ()) }
}

// ── endorsing, made easy ──
// The mods you have that you have not endorsed (nor said "not for me" to), so Library can offer Endorse all.
// Endorsed and declined mods are remembered locally ("endorse.done", "endorse.no"), and Nexus's own list is read
// when signed in (cached a day).

fn ids(state: &State<'_, AppState>, key: &str) -> std::collections::BTreeSet<u32> {
    state.db.lock().unwrap().setting(key).ok().flatten().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}
fn put_ids(state: &State<'_, AppState>, key: &str, v: &std::collections::BTreeSet<u32>) -> Result<()> {
    state.db.lock().unwrap().set_setting(key, &serde_json::to_string(v).unwrap_or_default())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EndorseCandidate { pub mod_id: u32, pub name: String, pub version: String }
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EndorseStatus { pub candidates: Vec<EndorseCandidate>, pub endorsed: Vec<u32>, pub signed_in: bool }

#[tauri::command]
pub async fn endorse_status(state: State<'_, AppState>) -> Result<EndorseStatus> {
    let mut done = ids(&state, "endorse.done");
    let no = ids(&state, "endorse.no");
    let signed_in = state.nexus.signed_in();
    if signed_in {
        let now = pocket_core::db::now();
        let fresh = state.db.lock().unwrap().cache_get("endorse.remote", 86400, now).ok().flatten();
        let list: Option<Vec<pocket_core::nexus::rest::Endorsement>> = match fresh {
            Some(t) => serde_json::from_str(&t).ok(),
            None => match state.nexus.endorsements().await {
                Ok(l) => { let _ = state.db.lock().unwrap().cache_put("endorse.remote", &serde_json::to_string(&l).unwrap_or_default(), now); Some(l) }
                Err(_) => None,
            },
        };
        for e in list.into_iter().flatten().filter(|e| e.domain_name == pocket_core::GAME_DOMAIN || e.domain_name.is_empty()) {
            if e.status.eq_ignore_ascii_case("endorsed") || e.status.eq_ignore_ascii_case("abstained") { done.insert(e.mod_id); }
        }
    }
    // installed Nexus mods, once each, that have been here a day (Nexus wants a download and a little time first)
    let rows = pocket_core::install::list_installs(&state.db.lock().unwrap())?;
    let day_ago = pocket_core::db::now() - 86400;
    let mut seen = std::collections::BTreeSet::new();
    let candidates = rows.into_iter()
        .filter(|r| r.mod_id < 900_000_000 && !done.contains(&r.mod_id) && !no.contains(&r.mod_id) && r.installed_at < day_ago && seen.insert(r.mod_id))
        .map(|r| EndorseCandidate { mod_id: r.mod_id, name: r.name, version: r.version }).collect();
    Ok(EndorseStatus { candidates, endorsed: done.into_iter().collect(), signed_in })
}

/// Endorse several mods. Returns how many Nexus took and the first refusal, if any.
#[tauri::command]
pub async fn endorse_many(state: State<'_, AppState>, mods: Vec<(u32, String)>) -> Result<(usize, Option<String>)> {
    if !state.nexus.signed_in() { return Err(Error::NotSignedIn); }
    let mut done = ids(&state, "endorse.done");
    let (mut ok, mut first) = (0, None);
    for (id, version) in mods {
        match state.nexus.endorse(id, &version).await {
            Ok(_) => { ok += 1; done.insert(id); }
            Err(Error::Http { status: 403, .. }) => { first.get_or_insert_with(|| "Download the mod from Nexus first, then wait a few minutes to endorse".to_string()); }
            Err(e @ Error::Throttled { .. }) => { first.get_or_insert(e.to_string()); break; }
            Err(e) => { first.get_or_insert(e.to_string()); }
        }
    }
    put_ids(&state, "endorse.done", &done)?;
    Ok((ok, first))
}

/// "Not for me": never offer these mods for endorsing again.
#[tauri::command]
pub async fn endorse_decline(state: State<'_, AppState>, mod_ids: Vec<u32>) -> Result<()> {
    let mut no = ids(&state, "endorse.no");
    no.extend(mod_ids);
    put_ids(&state, "endorse.no", &no)
}

/// Remember one endorsed from elsewhere in the app (a mod's page or menu).
#[tauri::command]
pub async fn endorse_mark(state: State<'_, AppState>, mod_id: u32) -> Result<()> {
    let mut done = ids(&state, "endorse.done");
    done.insert(mod_id);
    put_ids(&state, "endorse.done", &done)
}
