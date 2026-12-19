//! Window identity is fixed at launch, even when the document later navigates.
use super::*;
use omasium_store::SavedProfile;
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub(crate) struct WebAppLaunch {
    pub id: String,
    pub profile: Option<SavedProfile>,
}

impl WebAppLaunch {
    pub fn resolve(raw: &str, profile: &str) -> Result<Self, String> {
        if !(raw.starts_with("https://") || raw.starts_with("http://"))
            || !matches!(Route::resolve_navigable(raw), Some(Route::Web(_)))
            || raw.split_once("://").is_none_or(|(_, rest)| {
                rest.split(['/', '?', '#'])
                    .next()
                    .is_none_or(|host| host.contains('@'))
            })
        {
            return Err("Web apps require an HTTP or HTTPS address without credentials".into());
        }
        let profile = profile.trim();
        let profile = if profile.eq_ignore_ascii_case("Main") {
            None
        } else {
            let store = open_default_store().ok_or("Cannot load browser profiles")?;
            let saved = store.load_profiles().map_err(|e| e.to_string())?;
            let mut matching = saved
                .into_iter()
                .filter(|p| !p.is_default && p.name.eq_ignore_ascii_case(profile));
            let selected = matching
                .next()
                .ok_or_else(|| format!("Unknown browser profile {profile}"))?;
            if matching.next().is_some()
                || selected.storage_key.as_deref().is_none_or(str::is_empty)
            {
                return Err("Ambiguous or missing profile storage".into());
            }
            Some(selected)
        };
        let key = profile
            .as_ref()
            .and_then(|p| p.storage_key.as_deref())
            .unwrap_or("main");
        let digest = Sha256::digest(format!("{key}\0{raw}"));
        let suffix: String = digest
            .iter()
            .take(10)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            id: format!("omasium-app-{suffix}"),
            profile,
        })
    }
}
