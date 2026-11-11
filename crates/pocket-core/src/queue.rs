//! The download queue. Free accounts need one click on the Nexus site per file ("Mod Manager Download"), so the
//! queue shows that cost up front, opens each file's page, catches the nxm:// link and moves on by itself. Pages and
//! downloads don't wait on each other: a caught link starts downloading at once and the next page opens straight
//! away, so the user can click through every page while the files come down. Premium accounts get direct links, so
//! the queue runs without stopping. Installs go one at a time. The runner (in the app shell) does the I/O; this
//! module is the state machine.

use crate::browse::{self, main_file};
use crate::cyberpunk::frameworks;
use crate::db::Db;
use crate::error::Result;
use crate::nexus::nxm::NxmLink;
use crate::nexus::NexusClient;
use serde::Serialize;
use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", tag = "state")]
pub enum ItemState {
    Waiting,
    /// Free account: the file's page is open and waits for the user's click.
    NeedsClick,
    Downloading { received: u64, total: Option<u64> },
    Installing,
    /// Installed, or staged waiting for a decision (conflicts, copy fallback, unknown files).
    Done { install_id: Option<i64>, note: Option<String> },
    Failed { message: String },
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    pub id: u64,
    pub mod_id: u32,
    pub file_id: u32,
    pub mod_name: String,
    pub file_name: String,
    pub version: String,
    /// Nexus's file name (`uri`), used for the download.
    pub uri: String,
    pub size: u64,
    /// Added because another queued mod requires it.
    pub required_by: Option<String>,
    /// Not a .zip/.7z/.rar: it cannot be installed automatically; its page opens in the app instead.
    pub manual_only: bool,
    pub state: ItemState,
    #[serde(skip)]
    pub nxm: Option<NxmLink>,
    /// Part of a collection (which asks for this very file), not a requirement (any copy of the mod will do).
    #[serde(default)]
    pub from_collection: bool,
}

impl QueueItem {
    pub fn is_open(&self) -> bool { !matches!(self.state, ItemState::Done { .. } | ItemState::Failed { .. }) }
    pub fn is_busy(&self) -> bool { matches!(self.state, ItemState::Downloading { .. } | ItemState::Installing) }
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub left: usize,
    /// How many still need a click on Nexus (free accounts).
    pub needs_click: usize,
    pub bytes_left: u64,
    pub running: bool,
    /// The queue is stopped on the user (a click, or a failure).
    pub waiting_on_user: bool,
    pub failed: usize,
    pub premium: bool,
    pub bytes_per_sec: Option<u64>,
    pub seconds_left: Option<u64>,
}

/// What the runner should do next.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Premium: ask Nexus for the link and download.
    FetchLink(u64),
    /// Free: a link has been caught; download with it.
    DownloadWith(u64),
    /// Free, or a manual-only file: show this item's page in the app and wait.
    OpenPage(u64),
}

/// Downloads that run at once. A link caught from Nexus expires, so it should start soon after the click rather than
/// wait for every file before it.
pub const PARALLEL: usize = 4;

#[derive(Debug, Default)]
pub struct Queue {
    pub items: Vec<QueueItem>,
    pub premium: bool,
    next_id: u64,
    /// All running downloads together, or the last such speed once they stop (for the time left).
    pub bytes_per_sec: Option<u64>,
    /// Each running download's speed, by item.
    speeds: std::collections::HashMap<u64, u64>,
}

impl Queue {
    /// Add an item unless the same file is already queued and not finished (a done or failed one is replaced, so the
    /// same file can go in again after it was removed). Returns its id.
    pub fn add(&mut self, mut item: QueueItem) -> u64 {
        if let Some(i) = self.items.iter().find(|i| i.mod_id == item.mod_id && i.file_id == item.file_id && i.is_open()) {
            return i.id;
        }
        self.items.retain(|i| !(i.mod_id == item.mod_id && i.file_id == item.file_id));
        self.next_id += 1;
        item.id = self.next_id;
        item.state = ItemState::Waiting;
        let id = item.id;
        self.items.push(item);
        id
    }

    pub fn get(&self, id: u64) -> Option<&QueueItem> { self.items.iter().find(|i| i.id == id) }
    pub fn get_mut(&mut self, id: u64) -> Option<&mut QueueItem> { self.items.iter_mut().find(|i| i.id == id) }
    pub fn set(&mut self, id: u64, state: ItemState) { if let Some(i) = self.get_mut(id) { i.state = state; } }
    pub fn remove(&mut self, id: u64) { self.items.retain(|i| i.id != id || i.is_busy()); }
    pub fn clear_finished(&mut self) { self.items.retain(|i| i.is_open()); }
    /// Try a failed item again. Its Nexus link is kept while it is still valid, so a retry needs no new click.
    pub fn retry(&mut self, id: u64) {
        if let Some(i) = self.get_mut(id) {
            if matches!(i.state, ItemState::Failed { .. }) {
                i.state = ItemState::Waiting;
                let now = crate::db::now();
                i.nxm = i.nxm.take().filter(|l| !l.expired(now));
            }
        }
    }

    /// The user picked this item: it goes next, ahead of the others still waiting (a failed one is tried again).
    /// Another item waiting on a click goes back to waiting; a link caught from its page still finds it. False when
    /// the item is gone, running or done.
    pub fn start(&mut self, id: u64) -> bool {
        self.retry(id);
        let Some(pos) = self.items.iter().position(|i| i.id == id) else { return false };
        if !self.items[pos].is_open() || self.items[pos].is_busy() { return false; }
        for i in self.items.iter_mut().filter(|i| i.id != id && i.state == ItemState::NeedsClick) { i.state = ItemState::Waiting; }
        let item = self.items.remove(pos);
        let to = self.items.iter().position(|i| i.is_open() && !i.is_busy()).unwrap_or(self.items.len());
        self.items.insert(to, item);
        true
    }

    pub fn summary(&self) -> Summary {
        let open: Vec<&QueueItem> = self.items.iter().filter(|i| i.is_open()).collect();
        let needs_click = if self.premium { open.iter().filter(|i| i.manual_only).count() } else { open.iter().filter(|i| i.nxm.is_none() && !i.is_busy()).count() };
        let bytes_left: u64 = open.iter().map(|i| match &i.state { ItemState::Downloading { received, .. } => i.size.saturating_sub(*received), _ => i.size }).sum();
        let running = open.iter().any(|i| i.is_busy());
        let failed = self.items.iter().filter(|i| matches!(i.state, ItemState::Failed { .. })).count();
        // a page waiting for its click waits on the user even while other files download
        let waiting_on_user = open.iter().any(|i| i.state == ItemState::NeedsClick) || (failed > 0 && open.is_empty());
        let seconds_left = self.bytes_per_sec.filter(|b| *b > 0).map(|b| bytes_left / b);
        Summary { left: open.len(), needs_click, bytes_left, running, waiting_on_user, failed, premium: self.premium, bytes_per_sec: self.bytes_per_sec, seconds_left }
    }

    /// A running download's speed. The queue's speed is all of them together.
    pub fn set_speed(&mut self, id: u64, bytes_per_sec: u64) {
        self.speeds.insert(id, bytes_per_sec);
        self.bytes_per_sec = Some(self.speeds.values().sum());
    }
    /// A download stopped. The last speed stays for the time left until another one starts.
    pub fn end_speed(&mut self, id: u64) { self.speeds.remove(&id); }

    /// The next step, or None when there is nothing to start now. Downloads and pages are separate: up to
    /// [`PARALLEL`] files download while one page at a time waits for its click, in queue order (dependencies were
    /// queued before the mods needing them). Call it again after starting each step.
    pub fn next_action(&self) -> Option<Action> {
        if self.items.iter().filter(|i| i.is_busy()).count() < PARALLEL {
            if let Some(i) = self.items.iter().find(|i| i.is_open() && !i.is_busy() && i.nxm.is_some()) { return Some(Action::DownloadWith(i.id)); }
            if self.premium {
                let fetch = self.items.iter().find(|i| !i.manual_only && matches!(i.state, ItemState::Waiting | ItemState::NeedsClick));
                if let Some(i) = fetch { return Some(Action::FetchLink(i.id)); }
            }
        }
        if self.items.iter().any(|i| i.state == ItemState::NeedsClick) { return None; }
        self.items.iter().find(|i| i.state == ItemState::Waiting && i.nxm.is_none() && (i.manual_only || !self.premium)).map(|i| Action::OpenPage(i.id))
    }

    /// A caught link that expired before its download could start is dropped, and its file waits for a click again
    /// (its page opens in turn) rather than failing.
    pub fn drop_expired_links(&mut self, now: i64) {
        for i in self.items.iter_mut().filter(|i| i.is_open() && !i.is_busy()) {
            if i.nxm.as_ref().is_some_and(|l| l.expired(now)) {
                i.nxm = None;
                i.state = ItemState::Waiting;
            }
        }
    }

    /// A caught nxm:// link: match it to the queued file, or queue it (the user clicked something else on Nexus).
    pub fn accept_nxm(&mut self, link: NxmLink, fallback: impl FnOnce(&NxmLink) -> QueueItem) -> u64 {
        if let Some(i) = self.items.iter_mut().find(|i| i.is_open() && i.mod_id == link.mod_id && i.file_id == link.file_id) {
            i.nxm = Some(link);
            i.state = ItemState::Waiting;
            return i.id;
        }
        // same mod, another file of it: the user picked a different file on the page, take that one
        if let Some(i) = self.items.iter_mut().find(|i| i.is_open() && !i.is_busy() && i.mod_id == link.mod_id) {
            i.file_id = link.file_id;
            i.nxm = Some(link);
            i.state = ItemState::Waiting;
            return i.id;
        }
        let mut item = fallback(&link);
        item.nxm = Some(link);
        let id = self.add(item.clone());
        if let Some(i) = self.get_mut(id) { i.nxm = item.nxm; }
        id
    }
}

/// Whether a Nexus file can be installed automatically. Its `uri` is usually the archive's name
/// (`Mod-123-1-0.zip`), but files listed in collections can carry a storage path with no extension
/// (`4c/ec/e3/4cece3d6-…`, seen live); those are taken as archives and checked by content when installed.
/// Keep the open items, so a restart (or a crash) does not lose the queue. Links from Nexus are not kept: they
/// expire, and the queue asks again.
pub fn save(db: &Db, q: &Queue) -> Result<()> {
    let tx = db.conn.unchecked_transaction()?;
    tx.execute("DELETE FROM queue_items", [])?;
    for i in q.items.iter().filter(|i| i.is_open() || matches!(i.state, ItemState::Failed { .. })) {
        tx.execute("INSERT INTO queue_items (id, data) VALUES (?1, ?2)", rusqlite::params![i.id as i64, serde_json::to_string(i).unwrap_or_default()])?;
    }
    tx.commit()?;
    Ok(())
}

/// The saved queue, with anything that was running set back to waiting.
pub fn load(db: &Db) -> Result<Queue> {
    let mut st = db.conn.prepare("SELECT data FROM queue_items ORDER BY id")?;
    let rows: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    let mut q = Queue::default();
    for r in rows {
        let Ok(mut i) = serde_json::from_str::<QueueItem>(&r) else { continue };
        if !matches!(i.state, ItemState::Failed { .. }) { i.state = ItemState::Waiting; }
        q.next_id = q.next_id.max(i.id);
        q.items.push(i);
    }
    Ok(q)
}

pub fn is_archive_name(uri: &str) -> bool {
    let name = uri.rsplit('/').next().unwrap_or(uri).to_lowercase();
    match name.rsplit_once('.') {
        Some((_, ext)) if ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()) && ext.chars().any(|c| c.is_ascii_alphabetic()) => matches!(ext, "zip" | "7z" | "rar"),
        _ => true,
    }
}

/// The local file name for a download: the archive's name, or `<mod>-<file>-<id>` for storage paths.
pub fn download_name(mod_id: u32, file_id: u32, uri: &str) -> String {
    let last = uri.rsplit('/').next().unwrap_or(uri);
    if uri.contains('/') || !last.contains('.') { format!("{mod_id}-{file_id}-{last}") } else { last.to_string() }
}

/// A mod's file and every Nexus mod it requires that is not installed, dependencies first.
/// Frameworks already detected in the game folder count as installed.
pub async fn with_dependencies(client: &NexusClient, db: &Mutex<Db>, mod_id: u32, file_id: u32, already: &BTreeSet<u32>) -> Result<Vec<QueueItem>> {
    let mut out: Vec<QueueItem> = Vec::new();
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut todo: VecDeque<(u32, Option<u32>, Option<String>, u32)> = VecDeque::from([(mod_id, Some(file_id), None, 0)]);
    while let Some((id, fid, required_by, depth)) = todo.pop_front() {
        if !seen.insert(id) { continue; }
        let d = match browse::detail(client, db, id, None).await {
            Ok(d) => d,
            // a requirement that is gone from Nexus (removed or hidden) must not stop the mod itself
            Err(crate::Error::Http { .. } | crate::Error::GraphQl(_) | crate::Error::Decode(_)) if depth > 0 => continue,
            Err(e) => return Err(e),
        };
        let file = match fid { Some(f) => d.files.iter().find(|x| x.file_id == f), None => main_file(&d.files) };
        let Some(file) = file else { continue };
        out.push(QueueItem {
            id: 0, mod_id: id, file_id: file.file_id, mod_name: d.detail.name.clone(), file_name: file.name.clone(), version: file.version.clone(),
            uri: file.uri.clone(), size: file.bytes(), required_by: required_by.clone(), manual_only: !is_archive_name(&file.uri), state: ItemState::Waiting, nxm: None, from_collection: false,
        });
        if depth >= 4 { continue; }
        for r in &d.detail.mod_requirements.nexus_requirements.nodes {
            if r.external_requirement || already.contains(&r.mod_id) || seen.contains(&r.mod_id) { continue; }
            todo.push_back((r.mod_id, None, Some(d.detail.name.clone()), depth + 1));
        }
    }
    // dependencies first: deepest last-found first, the asked-for mod at the end; frameworks before everything
    out.reverse();
    out.sort_by_key(|i| frameworks::by_mod_id(i.mod_id).is_none());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(m: u32, f: u32, uri: &str) -> QueueItem {
        QueueItem { id: 0, mod_id: m, file_id: f, mod_name: format!("m{m}"), file_name: "f".into(), version: "1".into(), uri: uri.into(), size: 1000,
            required_by: None, manual_only: !is_archive_name(uri), state: ItemState::Waiting, nxm: None, from_collection: false }
    }
    fn link(m: u32, f: u32) -> NxmLink { NxmLink::parse(&format!("nxm://cyberpunk2077/mods/{m}/files/{f}?key=k&expires=9999999999")).unwrap() }

    #[test]
    fn free_queue_shows_the_cost_and_advances_on_links() {
        let mut q = Queue::default();
        let a = q.add(item(1, 10, "a.zip"));
        let b = q.add(item(2, 20, "b.7z"));
        assert_eq!(q.add(item(1, 10, "a.zip")), a, "no duplicates");
        let s = q.summary();
        assert_eq!((s.left, s.needs_click, s.bytes_left), (2, 2, 2000));
        assert_eq!(q.next_action(), Some(Action::OpenPage(a)));
        q.set(a, ItemState::NeedsClick);
        assert!(q.summary().waiting_on_user);

        assert_eq!(q.next_action(), None, "one page at a time");

        q.accept_nxm(link(1, 10), |_| unreachable!());
        assert_eq!(q.next_action(), Some(Action::DownloadWith(a)));
        q.set(a, ItemState::Downloading { received: 400, total: Some(1000) });
        assert_eq!(q.next_action(), Some(Action::OpenPage(b)), "the next page doesn't wait for the download");
        assert_eq!(q.summary().bytes_left, 1600);
        q.set(b, ItemState::NeedsClick);
        assert_eq!(q.next_action(), None);
        assert!(q.summary().waiting_on_user && q.summary().running);
        q.set(a, ItemState::Done { install_id: Some(1), note: None });
        assert_eq!(q.summary().needs_click, 1);
    }

    #[test]
    fn caught_links_download_side_by_side_up_to_the_limit() {
        let mut q = Queue::default();
        let ids: Vec<u64> = (1..=PARALLEL as u32 + 1).map(|m| q.add(item(m, m * 10, "x.zip"))).collect();
        for m in 1..=PARALLEL as u32 + 1 { q.accept_nxm(link(m, m * 10), |_| unreachable!()); }
        for id in &ids[..PARALLEL] {
            assert_eq!(q.next_action(), Some(Action::DownloadWith(*id)));
            q.set(*id, ItemState::Downloading { received: 0, total: None });
        }
        assert_eq!(q.next_action(), None, "the last link waits for a free slot");
        q.set(ids[0], ItemState::Done { install_id: None, note: None });
        assert_eq!(q.next_action(), Some(Action::DownloadWith(ids[PARALLEL])));
    }

    #[test]
    fn an_expired_link_asks_for_its_click_again() {
        let mut q = Queue::default();
        let a = q.add(item(1, 10, "a.zip"));
        q.accept_nxm(NxmLink::parse("nxm://cyberpunk2077/mods/1/files/10?key=k&expires=100").unwrap(), |_| unreachable!());
        q.drop_expired_links(50);
        assert_eq!(q.next_action(), Some(Action::DownloadWith(a)), "still good");
        q.drop_expired_links(200);
        assert!(q.get(a).unwrap().nxm.is_none());
        assert_eq!(q.next_action(), Some(Action::OpenPage(a)));
    }

    #[test]
    fn speeds_add_up() {
        let mut q = Queue::default();
        q.set_speed(1, 100);
        q.set_speed(2, 300);
        assert_eq!(q.bytes_per_sec, Some(400));
        q.end_speed(1);
        q.set_speed(2, 200);
        assert_eq!(q.bytes_per_sec, Some(200));
    }

    #[test]
    fn premium_runs_without_clicks_except_manual_files() {
        let mut q = Queue { premium: true, ..Default::default() };
        let a = q.add(item(1, 10, "a.zip"));
        let m = q.add(item(2, 20, "Setup.exe"));
        assert_eq!(q.summary().needs_click, 1);
        assert_eq!(q.next_action(), Some(Action::FetchLink(a)));
        q.set(a, ItemState::Downloading { received: 0, total: None });
        assert_eq!(q.next_action(), Some(Action::OpenPage(m)), "a manual file's page doesn't hold up the downloads");
        q.set(m, ItemState::NeedsClick);
        assert_eq!(q.next_action(), None);
    }

    #[test]
    fn a_link_for_another_file_or_mod_is_taken() {
        let mut q = Queue::default();
        let a = q.add(item(1, 10, "a.zip"));
        assert_eq!(q.accept_nxm(link(1, 11), |_| unreachable!()), a);
        assert_eq!(q.get(a).unwrap().file_id, 11);
        let n = q.accept_nxm(link(7, 70), |l| item(l.mod_id, l.file_id, "x.zip"));
        assert_ne!(n, a);
        assert!(q.get(n).unwrap().nxm.is_some());
    }

    #[test]
    fn the_queue_survives_a_restart() {
        let db = Db::memory().unwrap();
        let mut q = Queue::default();
        let a = q.add(item(1, 10, "a.zip"));
        q.add(item(2, 20, "b.zip"));
        q.set(a, ItemState::Downloading { received: 5, total: Some(10) });
        q.accept_nxm(link(2, 20), |_| unreachable!());
        save(&db, &q).unwrap();
        let back = load(&db).unwrap();
        assert_eq!(back.items.len(), 2);
        assert!(back.items.iter().all(|i| i.state == ItemState::Waiting && i.nxm.is_none()));
        let mut back = back;
        assert!(back.add(item(3, 30, "c.zip")) > 2, "ids keep counting");
    }

    #[test]
    fn file_names_from_nexus() {
        assert!(is_archive_name("ArchiveXL-4198-1-28-6.zip"));
        assert!(!is_archive_name("Setup-1-0.exe"));
        assert!(is_archive_name("4c/ec/e3/4cece3d6-4ffb-4c5a-b4d0-12635932ae9e"), "storage path from a collection");
        assert!(is_archive_name("My.Mod.v1.2"), "dots in a name are not an extension");
        assert_eq!(download_name(1, 2, "4c/ec/e3/4cece3d6"), "1-2-4cece3d6");
        assert_eq!(download_name(1, 2, "A-1.7z"), "A-1.7z");
    }

    #[test]
    fn a_picked_item_goes_next() {
        let mut q = Queue::default();
        let a = q.add(item(1, 10, "a.zip"));
        let b = q.add(item(2, 20, "b.zip"));
        let c = q.add(item(3, 30, "c.zip"));
        q.set(a, ItemState::NeedsClick);
        assert!(q.start(c));
        assert_eq!(q.next_action(), Some(Action::OpenPage(c)));
        assert_eq!(q.get(a).unwrap().state, ItemState::Waiting, "the page it replaced waits again");
        // a link from the old page still lands on its item
        assert_eq!(q.accept_nxm(link(1, 10), |_| unreachable!()), a);
        // a running or finished item can't be picked
        q.set(b, ItemState::Downloading { received: 0, total: None });
        assert!(!q.start(b));
        q.set(b, ItemState::Done { install_id: None, note: None });
        assert!(!q.start(b));
        // a failed one is tried again
        q.set(c, ItemState::Failed { message: "x".into() });
        assert!(q.start(c));
        assert_eq!(q.get(c).unwrap().state, ItemState::Waiting);
        assert!(!q.start(99));
    }

    #[test]
    fn a_finished_file_can_be_queued_again() {
        let mut q = Queue::default();
        let a = q.add(item(1, 10, "a.zip"));
        q.set(a, ItemState::Done { install_id: Some(1), note: None });
        let b = q.add(item(1, 10, "a.zip"));
        assert_ne!(a, b);
        assert_eq!(q.items.len(), 1);
        assert_eq!(q.next_action(), Some(Action::OpenPage(b)));
        // a link for it from Nexus queues it too, instead of landing on the finished one
        q.set(b, ItemState::Done { install_id: Some(1), note: None });
        let c = q.accept_nxm(link(1, 10), |l| item(l.mod_id, l.file_id, "a.zip"));
        assert_eq!(q.next_action(), Some(Action::DownloadWith(c)));
    }

    #[test]
    fn failures_and_retry() {
        let mut q = Queue::default();
        let a = q.add(item(1, 10, "a.zip"));
        q.set(a, ItemState::Failed { message: "x".into() });
        assert_eq!(q.summary().failed, 1);
        assert!(q.summary().waiting_on_user);
        q.retry(a);
        assert_eq!(q.get(a).unwrap().state, ItemState::Waiting);
    }
}
