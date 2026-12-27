//! Run before the first database migration or CEF launch. The guard lives
//! outside the exchanged tree, so launch and rollback cannot race each other.
use omasium_store::Store;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MARKER: &str = ".omasium-build";
const DB: &str = "omasium.sqlite";
const BUSY: &str = "Close all Omasium windows before changing the profile.";
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("Expected an ordinary profile directory"));
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path, cef: bool) -> io::Result<()> {
    private_dir(to)?;
    if !from.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("Invalid source directory"));
    }
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        let dst = to.join(&name);
        let name = name.to_string_lossy();
        if name == "omasium.session.lock"
            || (cef
                && matches!(
                    name.as_ref(),
                    "SingletonLock"
                        | "SingletonCookie"
                        | "SingletonSocket"
                        | "GPUCache"
                        | "Code Cache"
                        | "Cache"
                        | "ShaderCache"
                        | "GrShaderCache"
                        | "DawnCache"
                        | "Crashpad"
                ))
        {
            continue;
        }
        // Never follow symlinks or copy sockets and devices into the backup.
        if kind.is_dir() {
            copy_tree(&entry.path(), &dst, cef || name == "cef-profiles")?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &dst)?;
            File::open(&dst)?.sync_all()?;
        }
    }
    File::open(to)?.sync_all()
}

struct Profile {
    root: PathBuf,
    backups: PathBuf,
    guard: File,
}

impl Profile {
    fn open(root: PathBuf) -> io::Result<Self> {
        let backups = root.with_file_name("omasium-backups");
        private_dir(&backups)?;
        if backups.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "The omasium-backups directory must be private (0700)",
            ));
        }
        let guard = File::options()
            .create(true)
            .truncate(false)
            .mode(0o600)
            .write(true)
            .open(backups.join(".lock"))?;
        Ok(Self {
            root,
            backups,
            guard,
        })
    }

    fn exclusive(&self) -> io::Result<File> {
        self.guard.try_lock().map_err(|_| io::Error::other(BUSY))?;
        private_dir(&self.root)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .mode(0o600)
            .write(true)
            .open(self.root.join("omasium.session.lock"))?;
        lock.try_lock().map_err(|_| io::Error::other(BUSY))?;
        if let Ok(link) = fs::read_link(self.root.join("cef-profiles/SingletonLock"))
            && let Some((_, pid)) = link.to_string_lossy().rsplit_once('-')
            && let Ok(pid) = pid.parse::<u32>()
            && Path::new("/proc").join(pid.to_string()).exists()
        {
            return Err(io::Error::other(BUSY));
        }
        Ok(lock)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.backups)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type()?.is_dir()
                && let Some(("auto" | "manual" | "undo", stamp)) = id.split_once('-')
                && !stamp.is_empty()
                && stamp.bytes().all(|c| c.is_ascii_digit())
                && entry.path().join(DB).is_file()
            {
                ids.push(id);
            }
        }
        ids.sort();
        Ok(ids)
    }

    fn id(&self, kind: &str) -> io::Result<String> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let id = format!("{kind}-{stamp:020}");
        if self.backups.join(&id).try_exists()? {
            return Err(io::Error::other("Backup already exists"));
        }
        Ok(id)
    }

    fn backup(&self, kind: &str) -> io::Result<String> {
        if !self.root.join(DB).symlink_metadata()?.is_file() {
            return Err(io::Error::other("Missing profile database"));
        }
        let id = self.id(kind)?;
        let stage = tempfile::tempdir_in(&self.backups)?;
        copy_tree(&self.root, stage.path(), false)?;
        fs::rename(stage.path(), self.backups.join(&id))?;
        File::open(&self.backups)?.sync_all()?;
        Ok(id)
    }

    fn prepare(&self, build: &str) -> io::Result<()> {
        let marker = self.root.join(MARKER);
        if fs::read_to_string(&marker).as_deref().ok() == Some(build) {
            return Ok(());
        }
        let _lock = self.exclusive()?;
        if self.root.join(DB).try_exists()? {
            eprintln!("omasium: saving a pre-update profile backup");
            self.backup("auto")?;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&self.root)?;
        tmp.write_all(build.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(marker)?;
        for old in self
            .list()?
            .iter()
            .rev()
            .filter(|v| v.starts_with("auto-"))
            .skip(3)
        {
            fs::remove_dir_all(self.backups.join(old))?;
        }
        Ok(())
    }

    fn restore(&self, id: &str) -> io::Result<String> {
        if !self.list()?.iter().any(|entry| entry == id) {
            return Err(io::Error::other("Unknown backup ID"));
        }
        let undo = self.id("undo")?;
        let stage = tempfile::tempdir_in(&self.backups)?;
        copy_tree(&self.backups.join(id), stage.path(), false)?;
        Store::prepare_profile_restore(&stage.path().join(DB), super::agent_access::PREF)
            .map_err(io::Error::other)?;
        Store::prepare_profile_restore(&stage.path().join(DB), super::agent_access::SESSION_PREF)
            .map_err(io::Error::other)?;
        Store::prepare_profile_restore(&stage.path().join(DB), super::agent_access::ORGANIZE_PREF)
            .map_err(io::Error::other)?;
        Store::prepare_profile_restore(
            &stage.path().join(DB),
            super::agent_access::ORGANIZE_SESSION_PREF,
        )
        .map_err(io::Error::other)?;
        // Persist the staging directory before the atomic exchange. No failure
        // after exchange can accidentally drop the original profile.
        let previous = self.backups.join(&undo);
        fs::rename(stage.path(), &previous)?;
        if let Err(error) = renameat_with(CWD, &previous, CWD, &self.root, RenameFlags::EXCHANGE) {
            let _ = fs::remove_dir_all(previous);
            return Err(error.into());
        }
        File::open(&self.backups)?.sync_all()?;
        File::open(self.root.parent().unwrap())?.sync_all()?;
        Ok(undo)
    }
}

fn default_profile() -> io::Result<Profile> {
    let path = super::shell::cef_engine::default_store_path()
        .ok_or_else(|| io::Error::other("Missing data home"))?;
    Profile::open(path.parent().unwrap().to_owned())
}

struct ProfileGuard {
    _file: File,
}
impl gpui::Global for ProfileGuard {}

pub(super) fn install(cx: &mut gpui::App) -> io::Result<()> {
    let profile = default_profile()?;
    // A runtime change can migrate Chromium even when the shell version is unchanged.
    let engine = std::env::current_exe()?.with_file_name("omasium-cef");
    let runtime = engine
        .canonicalize()
        .ok()
        .and_then(|path| path.with_file_name("libcef.so").metadata().ok())
        .and_then(|meta| {
            meta.modified().ok().map(|t| {
                (
                    meta.len(),
                    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                )
            })
        });
    profile.prepare(&format!("{VERSION} {runtime:?}"))?;
    profile
        .guard
        .try_lock_shared()
        .map_err(|_| io::Error::other(BUSY))?;
    cx.set_global(ProfileGuard {
        _file: profile.guard,
    });
    Ok(())
}

pub(super) fn command(action: &str) -> io::Result<()> {
    let profile = default_profile()?;
    if action == "--list-backups" {
        for id in profile.list()?.iter().rev() {
            let build =
                fs::read_to_string(profile.backups.join(id).join(MARKER)).unwrap_or_default();
            println!(
                "{id}  {}",
                build.split_whitespace().next().unwrap_or("pre-0.4.2")
            );
        }
        return Ok(());
    }
    let _lock = profile.exclusive()?;
    if let Some(id) = action.strip_prefix("--restore-backup=") {
        let undo = profile.restore(id)?;
        println!("Restored {id}. Previous profile saved as {undo}. Review agent approvals again.");
    } else {
        println!("{}", profile.backup("manual")?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backup_rotation_rollback_and_locking() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("omasium");
        let p = Profile::open(root.clone()).unwrap();
        p.prepare("one").unwrap();
        let mut store = Store::open(root.join(DB), "test").unwrap();
        store
            .set_preference(super::super::agent_access::PREF, Some("old"), 0)
            .unwrap();
        store
            .set_preference(
                super::super::agent_access::SESSION_PREF,
                Some("old-session"),
                0,
            )
            .unwrap();
        store
            .set_preference(
                super::super::agent_access::ORGANIZE_PREF,
                Some("old-org"),
                0,
            )
            .unwrap();
        store
            .set_preference(
                super::super::agent_access::ORGANIZE_SESSION_PREF,
                Some("old-org-session"),
                0,
            )
            .unwrap();
        drop(store);
        let other = Profile::open(root.clone()).unwrap();
        assert!(other.exclusive().is_err());
        let loc = root.join("cef-profiles/Default");
        fs::create_dir_all(loc.join("Cache")).unwrap();
        fs::write(loc.join("fixture"), "before").unwrap();
        std::os::unix::fs::symlink(dir.path(), loc.join("link")).unwrap();
        let manual = p.backup("manual").unwrap();
        p.prepare("one").unwrap();
        assert_eq!(p.list().unwrap().len(), 1);
        for ver in ["two", "three", "four", "five"] {
            p.prepare(ver).unwrap();
        }
        assert_eq!(p.list().unwrap().len(), 4);
        fs::write(loc.join("fixture"), "after").unwrap();
        assert!(p.restore("../omasium").is_err());
        let undo = p.restore(&manual).unwrap();
        assert_eq!(fs::read_to_string(loc.join("fixture")).unwrap(), "before");
        assert!(!loc.join("Cache").exists() && !loc.join("link").exists());
        assert_eq!(
            Store::open(root.join(DB), "test")
                .unwrap()
                .get_preference(super::super::agent_access::PREF)
                .unwrap(),
            None
        );
        assert_eq!(
            Store::open(root.join(DB), "test")
                .unwrap()
                .get_preference(super::super::agent_access::SESSION_PREF)
                .unwrap(),
            None
        );
        assert_eq!(
            Store::open(root.join(DB), "test")
                .unwrap()
                .get_preference(super::super::agent_access::ORGANIZE_PREF)
                .unwrap(),
            None
        );
        assert_eq!(
            Store::open(root.join(DB), "test")
                .unwrap()
                .get_preference(super::super::agent_access::ORGANIZE_SESSION_PREF)
                .unwrap(),
            None
        );
        p.restore(&undo).unwrap();
        assert_eq!(fs::read_to_string(loc.join("fixture")).unwrap(), "after");
    }
}
