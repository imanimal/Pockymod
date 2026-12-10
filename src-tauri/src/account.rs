//! The signed-in Nexus account, and what it is entitled to.
//!
//! Who is signed in, and whether they have Premium, comes from one place: Nexus's answer to `users/validate`, asked
//! with the sign-in's access token. Nothing is read out of the token, and nothing about the account is kept between
//! runs. Nexus is asked at start, after signing in, each time the access token is renewed, when something needs the
//! answer and there is none, and on Check again.
//!
//! When the last ask didn't go through there is no account and no Premium, whatever the reason. The reason only
//! decides what happens to the sign-in:
//! - Nexus can't be asked (offline, a timeout, throttled, a server error): the sign-in is kept for the next try.
//! - Nexus refuses the sign-in (a 401 that a fresh access token doesn't fix, or a refresh token it no longer takes):
//!   the sign-in ends on this PC and the saved refresh token is deleted.
//! - Anything else (a 403, an answer that can't be read): the sign-in is kept.
//!
//! Every reader goes through `user` and `premium` and every writer through `set`, `forget` and `not_premium`, so the
//! queue's Premium switch can't drift from the account. The window hears each change as an `account` event.
use crate::state::AppState;
use pocket_core::nexus::rest::NexusUser;
use pocket_core::{Error, Result};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

/// What the window is told when the account changes.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountNow { signed_in: bool, user: Option<NexusUser> }

/// The account as Nexus last reported it. None when signed out, and until Nexus has answered.
pub fn user(state: &AppState) -> Option<NexusUser> {
    if !state.nexus.signed_in() { return None; }
    state.user.read().unwrap().clone()
}

pub fn premium(state: &AppState) -> bool { user(state).is_some_and(|u| u.is_premium) }

fn tell(app: &AppHandle, state: &AppState) {
    let _ = app.emit("account", AccountNow { signed_in: state.nexus.signed_in(), user: user(state) });
}

/// What Nexus listed for the account before this one isn't this one's.
fn drop_account_cache(state: &AppState) { let _ = state.db.lock().unwrap().cache_drop("endorse.remote"); }

/// Keep Nexus's answer. Going Premium starts the files that were waiting for a click.
pub fn set(app: &AppHandle, state: &AppState, u: NexusUser) {
    let before = state.user.read().unwrap().clone();
    if before.as_ref().map(|b| b.user_id) != Some(u.user_id) { drop_account_cache(state); }
    let same = before.as_ref().is_some_and(|b| b.user_id == u.user_id && b.name == u.name && b.is_premium == u.is_premium && b.is_supporter == u.is_supporter);
    let was = std::mem::replace(&mut state.queue.lock().unwrap().premium, u.is_premium);
    let now = u.is_premium;
    *state.user.write().unwrap() = Some(u);
    if !same { tell(app, state); }
    if was != now { crate::runner::emit(app); }
    if now && !was { state.pump.notify_one(); }
}

/// Forget the account and what it was entitled to.
pub fn forget(app: &AppHandle, state: &AppState) {
    let had = state.user.write().unwrap().take().is_some();
    let was = std::mem::replace(&mut state.queue.lock().unwrap().premium, false);
    drop_account_cache(state);
    if had { tell(app, state); }
    if was { crate::runner::emit(app); }
}

/// Nexus refused something only Premium gets: the account isn't Premium, until Nexus says so again.
pub fn not_premium(app: &AppHandle, state: &AppState) {
    let changed = state.user.write().unwrap().as_mut().is_some_and(|u| std::mem::replace(&mut u.is_premium, false));
    let was = std::mem::replace(&mut state.queue.lock().unwrap().premium, false);
    if changed { tell(app, state); }
    if was { crate::runner::emit(app); }
}

/// End the sign-in on this PC: the client lets go of its tokens and the refresh token leaves Credential Manager.
pub fn end_sign_in(state: &AppState) {
    state.nexus.set_sign_in(None);
    let _ = state.sign_in.clear();
}

/// Ask Nexus whose sign-in this is. A 401 gets one more try, which fetches a new access token first.
pub async fn ask(state: &AppState) -> Result<NexusUser> {
    match state.nexus.validate().await {
        Err(Error::SignedOut) if state.nexus.signed_in() => state.nexus.validate().await,
        r => r,
    }
}

async fn check_now(app: &AppHandle, state: &AppState) -> Option<Error> {
    match ask(state).await {
        Ok(u) => { set(app, state, u); None }
        Err(e) => {
            if matches!(e, Error::SignedOut) { end_sign_in(state); }
            forget(app, state);
            Some(e)
        }
    }
}

/// Check the account with Nexus and act on the answer as the top of this file says. Returns why, when the check
/// didn't go through.
pub async fn check(app: &AppHandle, state: &AppState) -> Option<Error> {
    let _one = state.account_check.lock().await;
    check_now(app, state).await
}

/// Whether the account has Premium, asking Nexus first when signed in with no answer yet.
pub async fn premium_now(app: &AppHandle, state: &AppState) -> bool {
    if state.nexus.signed_in() && user(state).is_none() { check(app, state).await; }
    premium(state)
}

/// The signed-in member, asking Nexus first when there is no answer yet. None when signed out.
pub async fn member(app: &AppHandle, state: &AppState) -> Result<Option<NexusUser>> {
    if !state.nexus.signed_in() { return Ok(None); }
    if let Some(u) = user(state) { return Ok(Some(u)); }
    match check(app, state).await { None => Ok(user(state)), Some(e) => Err(e) }
}

/// Follow the client's sign-in from here on. A renewed refresh token is saved. A renewed access token means what
/// Nexus said about the account is asked again. A sign-in Nexus ended takes the account with it.
pub fn watch(app: &AppHandle) {
    let h = app.clone();
    app.state::<AppState>().nexus.set_token_saver(std::sync::Arc::new(move |tokens| {
        let state = h.state::<AppState>();
        let _ = match tokens.and_then(|t| t.refresh.as_ref()) { Some(r) => state.sign_in.set(r), None => state.sign_in.clear() };
        if tokens.is_none() { forget(&h, &state); return; }
        let h = h.clone();
        tauri::async_runtime::spawn(async move {
            let state = h.state::<AppState>();
            // a check that is running is the one that fetched the new token, and its answer is already the new one
            let Ok(_one) = state.account_check.try_lock() else { return };
            check_now(&h, &state).await;
        });
    }));
}
