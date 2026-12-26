//! Only the process owning the database lock may reconcile missing session rows.
//! Each GPUI window contributes its complete set of ordinary workspaces.
use omasium_core::BrowserState;
use omasium_store::{SessionSnapshot, Store};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

#[derive(Debug, Default, PartialEq)]
pub(crate) enum Startup {
    #[default]
    Normal,
    Fresh,
    RecoverAll,
    Latest(BTreeSet<String>),
    Selected(BTreeSet<String>),
}

pub(super) fn group_id(snapshot: &SessionSnapshot) -> Result<String, String> {
    snapshot
        .windows
        .first()
        .map(|w| w.id.as_ulid().to_string())
        .ok_or_else(|| "Invalid empty recovery window".into())
}

pub(crate) fn list_recovery(path: &Path) -> Result<(), String> {
    let groups = Store::read_recovery(path)
        .map_err(|e| e.to_string())?
        .ok_or("No recovery checkpoint is available")?;
    let windows = groups
        .iter()
        .map(|g| {
            Ok(serde_json::json!({
                "window_id": group_id(g)?, "tabs": g.tabs.len(), "workspaces": g.workspaces.len(),
                "pins": g.pins.len()+g.global_pins.len(),
            }))
        })
        .collect::<Result<Vec<_>, String>>()?;
    println!("{}", serde_json::json!({"windows":windows}));
    Ok(())
}

impl Startup {
    pub fn selected(ids: &str) -> Result<Self, String> {
        let mut selected = BTreeSet::new();
        for id in ids.split(',') {
            if id.len() != 26
                || !id.bytes().all(|c| c.is_ascii_alphanumeric())
                || !selected.insert(id.to_ascii_uppercase())
            {
                return Err("Supply distinct window IDs from --list-recovery".into());
            }
        }
        Ok(Self::Selected(selected))
    }

    fn recover(&self, raw: &str) -> Result<Vec<SessionSnapshot>, String> {
        let mut groups: Vec<SessionSnapshot> =
            serde_json::from_str(raw).map_err(|e| e.to_string())?;
        let mut seen = BTreeSet::new();
        for group in &groups {
            if !seen.insert(group_id(group)?) {
                return Err("Ambiguous recovery window IDs".into());
            }
        }
        if let Self::Selected(ids) | Self::Latest(ids) = self {
            if !ids.is_subset(&seen) {
                return Err("Unknown recovery window. Run --list-recovery again".into());
            }
            groups.retain(|group| ids.contains(&group.windows[0].id.as_ulid().to_string()));
        }
        if groups.is_empty() {
            return Err("No recovery windows are available".into());
        }
        Ok(groups)
    }
}

#[derive(Clone)]
pub(crate) struct Session(Rc<Owner>);
impl gpui::Global for Session {}

/// Counts a window that closes before its view is built as restored. Until every window is, nothing
/// new is saved.
pub(crate) struct RestoreGuard(Option<Session>);
impl RestoreGuard {
    pub fn new(restoring: bool, cx: &gpui::App) -> Self {
        Self(cx.try_global::<Session>().filter(|_| restoring).cloned())
    }
    /// From here on the view itself says when it is restored.
    pub fn built(mut self) {
        self.0 = None;
    }
}
impl Drop for RestoreGuard {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.restored();
        }
    }
}

struct Owner {
    windows: RefCell<BTreeMap<u64, Arc<BrowserState>>>,
    restoring: Cell<usize>,
    paused: Cell<usize>,
    tx: mpsc::SyncSender<Wake>,
    pending: Arc<Mutex<Pending>>,
    worker: RefCell<Option<thread::JoinHandle<()>>>,
}

enum Wake {
    Update,
    Flush(mpsc::Sender<()>),
    Stop,
}

#[derive(Default)]
struct Pending {
    checkpoint: Option<Vec<Arc<BrowserState>>>,
    days: Option<u32>,
    error: Option<String>,
}

impl Session {
    pub fn open(
        path: &Path,
        restore: bool,
        days: u32,
        startup: Startup,
    ) -> Result<(Self, Vec<SessionSnapshot>), String> {
        let mut store = Store::open(path, "session").map_err(|e| e.to_string())?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("session.lock"))
            .map_err(|e| e.to_string())?;
        lock.try_lock()
            .map_err(|e| format!("session is already in use ({e})"))?;
        let preference = |key| store.get_preference(key).map_err(|e| e.to_string());
        let interrupted = preference("session.clean_exit")?.as_deref() == Some("0");
        let backup_key = "session.recovery.v1";
        let recover = matches!(
            startup,
            Startup::RecoverAll | Startup::Selected(_) | Startup::Latest(_)
        );
        let restore = restore && startup != Startup::Fresh;
        let mut previous = None;
        let groups = if matches!(startup, Startup::Latest(_)) {
            let all = store.load_session_groups().map_err(|e| e.to_string())?;
            let raw = serde_json::to_string(&all).map_err(|e| e.to_string())?;
            let selected = startup.recover(&raw)?;
            previous = Some(raw);
            selected
        } else if recover {
            let raw = preference(backup_key)?.ok_or("No recovery checkpoint is available")?;
            startup.recover(&raw)?
        } else if restore {
            let mut groups = store.load_session_groups().map_err(|e| e.to_string())?;
            groups
                .retain(|g| !g.tabs.is_empty() || !g.pins.is_empty() || !g.global_pins.is_empty());
            groups
        } else {
            // Keep a deliberate fresh start reversible. When restoration is
            // disabled retain the interrupted work only for explicit recovery.
            if interrupted || startup == Startup::Fresh {
                let latest = store.load_session_groups().map_err(|e| e.to_string())?;
                if !latest.is_empty() {
                    previous = Some(serde_json::to_string(&latest).map_err(|e| e.to_string())?);
                }
            }
            // Disabling open-tab restore must not discard the library, profiles
            // or workspace assignments on the next complete checkpoint.
            let mut library = store.load_session_snapshot().map_err(|e| e.to_string())?;
            library.tabs.clear();
            library.split_pairs.clear();
            for pin in &mut library.pins {
                pin.tab_id = None;
            }
            for pin in &mut library.global_pins {
                pin.tab_id = None;
            }
            for window in &mut library.windows {
                window.active_slot_kind = "none".into();
                window.active_tab_id = None;
                window.active_split_pair_id = None;
            }
            if library.windows.is_empty() {
                Vec::new()
            } else {
                vec![library]
            }
        };
        let now = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64
        };
        // Hold the previous session until every restored view has been adopted.
        // An invalid latest checkpoint must never replace a usable backup.
        let mut backup = if restore && !recover && !groups.is_empty() {
            Some(serde_json::to_string(&groups).map_err(|e| e.to_string())?)
        } else {
            previous
        };
        if !restore && !recover && backup.is_none() {
            store
                .set_preference(backup_key, None, now())
                .map_err(|e| e.to_string())?;
        }
        store
            .set_preference("session.clean_exit", Some("0"), now())
            .map_err(|e| e.to_string())?;
        let (tx, rx) = mpsc::sync_channel(1);
        let pending = Arc::new(Mutex::new(Pending::default()));
        if interrupted && restore && !groups.is_empty() {
            pending.lock().unwrap().error =
                Some("Restored your windows after an interrupted session".into());
        }
        let mailbox = pending.clone();
        let worker = thread::Builder::new()
            .name("session-store".into())
            .spawn(move || {
                let _lock = lock;
                let mut retention = days;
                let mut last_cleanup = None;
                let mut retry = None;
                loop {
                    let wake = match rx.recv_timeout(Duration::from_secs(60)) {
                        Ok(wake) => wake,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => Wake::Update,
                    };
                    let (checkpoint, changed) = {
                        let mut p = mailbox.lock().unwrap();
                        (p.checkpoint.take(), p.days.take())
                    };
                    if let Some(new_days) = changed {
                        retention = new_days;
                        last_cleanup = None;
                    }
                    // A later *complete* revision supersedes an uncommitted revision.
                    if let Some(states) = checkpoint.or_else(|| retry.take()) {
                        let views: Vec<_> = states.iter().map(AsRef::as_ref).collect();
                        let result = if let Some(raw) = &backup {
                            store.save_session_with_recovery(&views, raw)
                        } else {
                            store.save_session_groups(&views)
                        };
                        match result {
                            Ok(_) => {
                                backup = None;
                                retry = None;
                            }
                            Err(err) => {
                                eprintln!("omasium: session save failed: {err}");
                                mailbox.lock().unwrap().error =
                                    Some(format!("Session save failed. Retrying. {err}"));
                                retry = Some(states);
                            }
                        }
                    }
                    if retention > 0
                        && last_cleanup.is_none_or(|t: std::time::Instant| {
                            t.elapsed() >= Duration::from_secs(86400)
                        })
                    {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        match store.expire_history(now, retention, 500) {
                            Ok(500) => {
                                last_cleanup = None;
                            }
                            Ok(_) => last_cleanup = Some(std::time::Instant::now()),
                            Err(e) => eprintln!("omasium: history expiration failed: {e}"),
                        }
                    }
                    match wake {
                        Wake::Stop => {
                            if retry.is_none() && backup.is_none() {
                                let _ =
                                    store.set_preference("session.clean_exit", Some("1"), now());
                            }
                            break;
                        }
                        Wake::Flush(done) => {
                            let _ = done.send(());
                        }
                        Wake::Update => {}
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let session = Self(Rc::new(Owner {
            windows: RefCell::default(),
            restoring: Cell::new(groups.len()),
            paused: Cell::new(0),
            tx,
            pending,
            worker: RefCell::new(Some(worker)),
        }));
        Ok((session, groups))
    }

    pub fn publish(&self, key: u64, state: &BrowserState) {
        self.0
            .windows
            .borrow_mut()
            .insert(key, Arc::new(state.clone()));
        self.submit();
    }
    pub fn restored(&self) {
        self.0
            .restoring
            .set(self.0.restoring.get().saturating_sub(1));
        self.submit();
    }
    pub fn close(&self, key: u64) {
        let mut windows = self.0.windows.borrow_mut();
        if windows.remove(&key).is_none() {
            return;
        }
        drop(windows);
        self.submit();
        self.flush();
    }
    pub fn retention(&self, days: u32) {
        self.0.pending.lock().unwrap().days = Some(days);
        let _ = self.0.tx.try_send(Wake::Update);
    }
    pub fn take_error(&self) -> Option<String> {
        self.0.pending.lock().unwrap().error.take()
    }
    // A transfer can span asynchronous GPUI creation. Keep the prior durable
    // checkpoint until the destination owns the live tab.
    pub fn pause(&self) {
        self.0.paused.set(self.0.paused.get() + 1);
    }
    pub fn resume(&self) {
        self.0.paused.set(self.0.paused.get().saturating_sub(1));
        self.submit();
    }
    fn submit(&self) {
        if self.0.restoring.get() > 0 || self.0.paused.get() > 0 {
            return;
        }
        let windows = self.0.windows.borrow();
        if windows.is_empty() {
            return;
        }
        self.0.pending.lock().unwrap().checkpoint = Some(windows.values().cloned().collect());
        let _ = self.0.tx.try_send(Wake::Update);
    }
    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.0.tx.send(Wake::Flush(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
    /// Saves what is left and notes that the session ended well, or the next start would take it for
    /// a crash. Goes last: nothing is saved after this.
    pub fn end(&self) {
        self.0.end();
    }
}
impl Owner {
    fn end(&self) {
        if let Some(worker) = self.worker.take() {
            let _ = self.tx.send(Wake::Stop);
            let _ = worker.join();
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::cef_engine::{Page, ShellController};
    use omasium::Route;

    #[test]
    fn a_restored_window_closed_before_its_view_does_not_stop_saving() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("restore.sqlite");
        let mut store = Store::open(&db, "test").unwrap();
        let mut kept = ShellController::new_with_initial_page(Page::About, None).0;
        let closed = ShellController::new_with_initial_page(Page::About, None).0;
        store
            .save_session_groups(&[kept.state(), closed.state()])
            .unwrap();
        let (owner, groups) = Session::open(&db, true, 0, Startup::Normal).unwrap();
        assert_eq!(groups.len(), 2);
        RestoreGuard(Some(owner.clone())).built();
        kept.open_new_tab(Page::Start, None, true).unwrap();
        owner.publish(1, kept.state());
        owner.restored();
        owner.flush();
        assert_eq!(store.load_session_groups().unwrap().len(), 2);
        drop(RestoreGuard(Some(owner.clone())));
        owner.flush();
        let saved = store.load_session_groups().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].tabs.len(), kept.state().tabs().len());
    }

    #[test]
    fn recovery_survives_invalid_latest_manifest() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("recover.sqlite");
        let mut store = Store::open(&db, "test").unwrap();
        let mut shell = ShellController::new_with_initial_page(Page::About, None).0;
        store.save_session_groups(&[shell.state()]).unwrap();
        let old = store.load_session_groups().unwrap();
        let (owner, _) = Session::open(&db, true, 0, Startup::Normal).unwrap();
        shell.open_new_tab(Page::Start, None, true).unwrap();
        owner.publish(1, shell.state());
        owner.restored();
        owner.flush();
        assert_eq!(
            store.get_preference("session.revision").unwrap().as_deref(),
            Some("2")
        );
        drop(owner);
        assert_eq!(
            store
                .get_preference("session.clean_exit")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        store
            .set_preference("session.groups.v1", Some("broken"), 0)
            .unwrap();
        assert!(Session::open(&db, true, 0, Startup::Normal).is_err());
        let (_owner, recovered) = Session::open(&db, true, 0, Startup::RecoverAll).unwrap();
        assert_eq!(recovered, old);
    }

    #[test]
    fn application_checkpoint_is_atomic_across_detach_restart_and_close() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("session.sqlite");
        let (owner, _) = Session::open(&db, true, 0, Startup::Normal).unwrap();
        assert!(Session::open(&db, true, 0, Startup::Normal).is_err());
        let mut a = ShellController::new_with_initial_page(
            Page::Web(Route::Journal),
            Some(Store::open(&db, "reader").unwrap()),
        )
        .0;
        a.set_session_owner(Some(owner.clone()), 1);
        let (id, _) = a.open_new_tab(Page::Web(Route::Draft), None, true).unwrap();
        a.save_session_snapshot();
        owner.flush();
        let mut db_read = Store::open(&db, "inspect").unwrap();
        let initial = db_read.load_session_snapshot().unwrap();
        assert_eq!(initial.tabs.len(), 2);
        owner.pause();
        let (transfer, _) = a.detach_tab_live(id).unwrap();
        a.save_session_snapshot();
        owner.flush();
        assert_eq!(initial, db_read.load_session_snapshot().unwrap());
        let mut b = ShellController::new_with_detached_tab(
            &transfer,
            Some(Store::open(&db, "reader2").unwrap()),
        )
        .0;
        b.set_session_owner(Some(owner.clone()), 2);
        assert_eq!(b.active_tab_id(), Some(id));
        b.save_session_snapshot();
        owner.resume();
        for shell in [&mut b, &mut a] {
            shell.open_new_tab(Page::About, None, true).unwrap();
            shell.save_session_snapshot();
        }
        owner.flush();
        let groups = db_read.load_session_groups().unwrap();
        assert_eq!(groups.len(), 2);
        for group in &groups {
            assert_eq!(group.tabs.len(), 2);
            let restored = ShellController::new_from_snapshot(Page::Start, None, Some(group)).0;
            assert_eq!(restored.window_id(), group.windows[0].id);
            assert_eq!(restored.active_tab_id(), group.windows[0].active_tab_id);
            assert!(group.tabs.iter().all(|t| restored.tab(t.id).is_some()));
        }
        let committed = db_read.load_session_snapshot().unwrap();
        assert!(
            db_read
                .save_session_groups(&[a.state(), a.state()])
                .is_err()
        );
        assert_eq!(committed, db_read.load_session_snapshot().unwrap());
        owner.close(1);
        owner.close(2);
        let last = db_read.load_session_groups().unwrap();
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].windows[0].id, b.window_id());
        drop((a, b, owner));
        let (_owner, library) = Session::open(&db, false, 0, Startup::Normal).unwrap();
        assert_eq!(library.len(), 1);
        assert!(library[0].tabs.is_empty());
        assert_eq!(library[0].profiles, last[0].profiles);
        let fresh = ShellController::new_from_snapshot(Page::About, None, Some(&library[0])).0;
        assert_eq!(fresh.tab_count(), 1);
        assert_eq!(fresh.window_id(), last[0].windows[0].id);
        assert_eq!(
            fresh.active_tab().unwrap().current_url,
            Page::About.address()
        );
    }
}
