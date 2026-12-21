//! Share restored site icons between windows without waking cold tabs.
//! Store only bounded Chromium PNGs. Neither URLs nor profile names are filenames.
use super::*;
use omasium_core::{Profile, ProfileId, ProfileKind};
use sha2::{Digest, Sha256};
use std::cell::{OnceCell, RefCell};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::rc::Rc;

const LIMIT: usize = 1024;
type Icon = Arc<gpui::Image>;

#[derive(Clone, Default)]
pub(super) struct Cache(Rc<RefCell<Images>>);
impl gpui::Global for Cache {}

struct Images {
    directory: Option<PathBuf>,
    entries: BTreeMap<String, (SystemTime, OnceCell<Option<Icon>>)>,
}

fn key(profile: &Profile, url: &str) -> Option<String> {
    if profile.kind == ProfileKind::Private {
        return None;
    }
    let scope = if profile.is_default {
        "main"
    } else {
        profile.storage_key.as_deref()?
    };
    let url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let digest = Sha256::digest(format!("{}\0{}", scope, url.origin().ascii_serialization()));
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn decode(bytes: &[u8]) -> Option<Icon> {
    if bytes.len() > shell::icons::MAX_FAVICON_BYTES || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(256);
    limits.max_image_height = Some(256);
    limits.max_alloc = Some(2 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().ok()?;
    shell::icons::decode_favicon_image("image/png", bytes)
}

impl Default for Images {
    fn default() -> Self {
        let directory = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::home_dir().map(|p| p.join(".cache")))
            .map(|p| p.join("omasium/favicons"));
        let ephemeral =
            std::env::var_os("OMASIUM_EPHEMERAL_CEF").is_some_and(|v| v != "0" && !v.is_empty());
        Self::open(directory.filter(|_| !ephemeral))
    }
}

impl Images {
    fn open(directory: Option<PathBuf>) -> Self {
        let mut images = Self {
            directory: directory.clone(),
            entries: BTreeMap::new(),
        };
        let Some(dir) = directory else { return images };
        let Ok(entries) = fs::read_dir(dir) else {
            return images;
        };
        for file in entries.flatten() {
            let path = file.path();
            let Some(name) = path.file_stem().and_then(|v| v.to_str()) else {
                continue;
            };
            if path.extension().is_none_or(|v| v != "png")
                || name.len() != 64
                || !name.bytes().all(|b| b.is_ascii_hexdigit())
            {
                continue;
            }
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() > shell::icons::MAX_FAVICON_BYTES as u64 {
                continue;
            }
            images.entries.insert(
                name.to_owned(),
                (meta.modified().unwrap_or(UNIX_EPOCH), OnceCell::new()),
            );
            images.trim();
        }
        images
    }

    // Only decode icons that actually occur in a rail or a search result.
    // Remember corrupt entries as misses until Chromium supplies fresh bytes.
    fn get(&self, key: &str) -> Option<Icon> {
        let (_, cell) = self.entries.get(key)?;
        cell.get_or_init(|| {
            let path = self.directory.as_ref()?.join(format!("{key}.png"));
            let file = fs::File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut bytes = Vec::new();
            file.take(shell::icons::MAX_FAVICON_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            decode(&bytes)
        })
        .clone()
    }

    fn remove(&mut self, key: &str) {
        self.entries.remove(key);
        if let Some(dir) = &self.directory {
            let _ = fs::remove_file(dir.join(format!("{key}.png")));
        }
    }

    fn trim(&mut self) {
        if self.entries.len() > LIMIT
            && let Some((key, _)) = self.entries.iter().min_by_key(|(_, entry)| entry.0)
        {
            self.remove(&key.clone());
        }
    }

    fn put(&mut self, key: String, image: Icon, bytes: &[u8]) {
        if let Some((time, old)) = self.entries.get_mut(&key)
            && old
                .get()
                .and_then(Option::as_ref)
                .is_some_and(|icon| icon.bytes == bytes)
        {
            *time = SystemTime::now();
            return;
        }
        self.entries.insert(
            key.clone(),
            (SystemTime::now(), OnceCell::from(Some(image))),
        );
        self.trim();
        if let Some(dir) = &self.directory
            && fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .is_ok()
            && let Ok(mut file) = tempfile::NamedTempFile::new_in(dir)
            && file.write_all(bytes).is_ok()
        {
            let _ = file.persist(dir.join(format!("{key}.png")));
        }
    }
}

impl Shell {
    pub(super) fn store_favicon(
        &mut self,
        view_id: ViewId,
        page_url: &str,
        mime: &str,
        bytes: &[u8],
    ) -> bool {
        let Some(tab) = self.controller.tab_by_view(view_id) else {
            return false;
        };
        if mime != "image/png" || tab.current_url.split('#').next() != page_url.split('#').next() {
            return false;
        }
        let Some(image) = decode(bytes) else {
            return false;
        };
        if !tab.is_private
            && let Some(profile) = self.controller.state().profile(tab.profile_id)
            && let Some(name) = key(profile, page_url)
        {
            self.favicons
                .0
                .borrow_mut()
                .put(name, Arc::clone(&image), bytes);
        }
        self.favicons_by_view.insert(
            view_id,
            (shell::cef_engine::origin_from_url(page_url), image),
        );
        true
    }

    pub(super) fn favicon_for_tab(
        &self,
        view: Option<ViewId>,
        url: &str,
        profile: ProfileId,
    ) -> Option<Icon> {
        if let Some(id) = view
            && let Some((origin, img)) = self.favicons_by_view.get(&id)
            && *origin == shell::cef_engine::origin_from_url(url)
        {
            return Some(Arc::clone(img));
        }
        let name = key(self.controller.state().profile(profile)?, url)?;
        self.favicons.0.borrow().get(&name)
    }

    pub(super) fn favicon_for_url(&self, url: &str) -> Option<Icon> {
        self.favicon_for_tab(None, url, self.controller.active_profile_id())
    }

    pub(super) fn clear_site_icon(&mut self, profile: ProfileId, origin: &str) {
        if let Some(name) = self
            .controller
            .state()
            .profile(profile)
            .and_then(|p| key(p, origin))
        {
            self.favicons.0.borrow_mut().remove(&name);
            self.favicons_by_view.retain(|id, (site, _)| {
                site.as_deref() != Some(origin)
                    || self
                        .controller
                        .tab_by_view(*id)
                        .is_none_or(|tab| tab.profile_id != profile)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignore_broken_links_and_decode_bad_data_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let k = "a".repeat(64);
        let link = "b".repeat(64);
        let path = dir.path().join(format!("{k}.png"));
        fs::write(&path, b"broken").unwrap();
        std::os::unix::fs::symlink(&path, dir.path().join(format!("{link}.png"))).unwrap();
        let mut images = Images::open(Some(dir.path().to_owned()));
        assert_eq!(images.entries.len(), 1);
        assert!(images.entries[&k].1.get().is_none());
        assert!(images.get(&k).is_none());
        assert!(images.entries[&k].1.get().is_some());
        images.remove(&k);
        assert!(!path.exists());
    }
    #[test]
    fn restrict_icons_to_profile_and_origin() {
        let mut profile = Profile {
            id: ProfileId::from_ulid(Ulid::from_u128(1)),
            name: "example".into(),
            kind: ProfileKind::Human,
            storage_key: Some("one".into()),
            is_default: false,
        };
        let url = "https://Example.org:443/path?q=one";
        let a = key(&profile, url);
        assert!(a.is_some());
        assert_eq!(a, key(&profile, "https://example.org/other"));
        assert_ne!(a, key(&profile, "http://example.org/"));
        assert_ne!(a, key(&profile, "https://example.org:8080/"));
        profile.storage_key = Some("two".into());
        assert_ne!(a, key(&profile, url));
        profile.kind = ProfileKind::Private;
        assert!(key(&profile, url).is_none());
        assert!(decode(b"\x89PNG\r\n\x1a\ninvalid").is_none());
    }
}
