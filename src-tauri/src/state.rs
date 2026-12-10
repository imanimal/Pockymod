//! Shared app state: the Nexus client, the sign-in store, the local database and the download queue.
use pocket_core::credentials::{OsKeyring, SecretStore};
use pocket_core::nexus::oauth::Tokens;
use pocket_core::db::Db;
use pocket_core::deploy::DeployOptions;
use pocket_core::nexus::rest::NexusUser;
use pocket_core::nexus::NexusClient;
use pocket_core::queue::Queue;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::Notify;

pub struct AppState {
    pub nexus: Arc<NexusClient>,
    /// The refresh token of a Nexus sign-in.
    pub sign_in: Box<dyn SecretStore>,
    /// Stops the sign-in that is waiting for the browser.
    pub sign_in_cancel: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// The account as Nexus last reported it. Read and written through `account.rs` only.
    pub user: RwLock<Option<NexusUser>>,
    /// Held while Nexus is asked about the account, so two checks never overlap.
    pub account_check: tokio::sync::Mutex<()>,
    pub db: Arc<Mutex<Db>>,
    pub queue: Arc<Mutex<Queue>>,
    /// Wakes the queue runner.
    pub pump: Arc<Notify>,
    /// Queue items whose running download the user cancelled.
    pub cancel: Arc<Mutex<std::collections::HashSet<u64>>>,
    /// The library is being moved: the queue waits, so nothing is written to the old place meanwhile.
    pub moving: std::sync::atomic::AtomicBool,
    /// Files (mod, file) a background prefetch is downloading, so the queue never writes the same file at once.
    pub fetching: Mutex<std::collections::HashSet<(u32, u32)>>,
    /// Held by the queue while it installs: downloads run side by side, installs one at a time.
    pub installing: tokio::sync::Mutex<()>,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> pocket_core::Result<Self> {
        let sign_in: Box<dyn SecretStore> = Box::new(OsKeyring::nexus_sign_in());
        // the app no longer takes Nexus API keys: one saved by an older version is removed, not read
        let _ = OsKeyring::old_nexus_key().clear();
        let nexus = NexusClient::new()?;
        // a broken credential store must not stop the app: start signed out and let Settings report it
        // (what happens when the tokens change is in account.rs, set up once the app is running)
        if let Some(refresh) = sign_in.get().unwrap_or(None) { nexus.set_sign_in(Some(Tokens::from_refresh(refresh))); }
        let db = Db::open(&data_dir.join("pocket-mods.sqlite"))?;
        // old pages are useless once their TTL has passed; keep the file small
        let _ = db.cache_prune(pocket_core::db::now() - 7 * 86400);
        // (removed mods past their time are purged after start, off the main thread: lib.rs)
        Ok(AppState {
            nexus: Arc::new(nexus), sign_in, sign_in_cancel: Mutex::new(None), user: RwLock::new(None), account_check: Default::default(), db: Arc::new(Mutex::new(db)),
            queue: Arc::new(Mutex::new(Queue::default())), pump: Arc::new(Notify::new()), cancel: Arc::new(Mutex::new(Default::default())),
            moving: Default::default(), fetching: Default::default(), installing: Default::default(),
        })
    }
}

/// Where the game and the mod library are, from Settings.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Paths {
    pub game_dir: Option<PathBuf>,
    pub library_dir: Option<PathBuf>,
    pub allow_copy: bool,
}

impl Paths {
    pub fn load(db: &Db) -> Paths {
        let game_dir = db.setting("game.dir").ok().flatten().filter(|s| !s.is_empty()).map(PathBuf::from);
        let library_dir = db.setting("library.dir").ok().flatten().filter(|s| !s.is_empty()).map(PathBuf::from)
            .or_else(|| game_dir.as_deref().map(pocket_core::install::default_library));
        let allow_copy = db.setting("deploy.allowCopy").ok().flatten().as_deref() == Some("1");
        Paths { game_dir, library_dir, allow_copy }
    }
    pub fn require(&self) -> pocket_core::Result<(PathBuf, PathBuf)> {
        match (&self.game_dir, &self.library_dir) {
            (Some(g), Some(l)) => Ok((g.clone(), l.clone())),
            _ => Err(pocket_core::Error::Invalid("Set the Cyberpunk 2077 folder in Settings first".into())),
        }
    }
    pub fn deploy_options(&self) -> DeployOptions { DeployOptions { allow_copy: self.allow_copy, ..Default::default() } }
}
