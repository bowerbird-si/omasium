//! Keeps this experiment out of the installed Omasium's files. A second Chromium on a live profile
//! corrupts it, and both shells write the same databases.
//!
//! Every XDG directory is replaced with one of our own that links to all the user has in theirs
//! but `omasium`. Theme, fonts, shell and editor configuration stay the user's.
use std::path::{Path, PathBuf};
use std::{env, fs, io};

const NAME: &str = "omasium-rune";
/// The variable and its default under `HOME`.
const DIRS: [(&str, Option<&str>); 5] = [
    ("XDG_CONFIG_HOME", Some(".config")),
    ("XDG_DATA_HOME", Some(".local/share")),
    ("XDG_STATE_HOME", Some(".local/state")),
    ("XDG_CACHE_HOME", Some(".cache")),
    ("XDG_RUNTIME_DIR", None),
];

pub fn enter() {
    // A child that is this program again, such as safe mode, has its directories already.
    if env::var_os("OMASIUM_RUNE_DIRS").is_some() {
        return;
    }
    let home = env::home_dir();
    for (name, default) in DIRS {
        let real = env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| Some(home.as_ref()?.join(default?)));
        let Some(real) = real else { continue };
        let private = real.join(NAME);
        if let Err(error) = mirror(&real, &private) {
            eprintln!(
                "omasium-rune: cannot prepare {}: {error}",
                private.display()
            );
            std::process::exit(1);
        }
        set(name, &private);
    }
    set("OMASIUM_RUNE_CLASS", Path::new(NAME));
    set("OMASIUM_RUNE_DIRS", Path::new("1"));
}

#[allow(unsafe_code)]
fn set(name: &str, value: &Path) {
    // SAFETY: called first thing in `main`, before any other thread exists.
    unsafe { env::set_var(name, value) }
}

/// Makes `private` show what `real` holds, except Omasium's own.
fn mirror(real: &Path, private: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, symlink};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(private)?;
    for entry in fs::read_dir(private)? {
        let entry = entry?;
        // Links whose target is gone.
        if entry.file_type()?.is_symlink() && !entry.path().exists() {
            fs::remove_file(entry.path())?;
        }
    }
    for entry in fs::read_dir(real)? {
        let name = entry?.file_name();
        if name == "omasium" || name == NAME {
            continue;
        }
        match symlink(real.join(&name), private.join(&name)) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
    }
    Ok(())
}
