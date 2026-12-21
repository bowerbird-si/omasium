//! An explicit, read-only release check. Never load a URL from the API response.
use super::*;
use semver::Version;

const API: &str = "https://api.github.com/repos/bowerbird-si/omasium/releases/latest";
pub(super) const RELEASES: &str = "https://github.com/bowerbird-si/omasium/releases/latest";

#[derive(serde::Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

fn latest_version(bytes: &[u8]) -> Option<Version> {
    let release: Release = serde_json::from_slice(bytes).ok()?;
    let version = Version::parse(release.tag_name.strip_prefix('v')?).ok()?;
    (!release.draft && !release.prerelease && version.pre.is_empty() && version.build.is_empty())
        .then_some(version)
}

fn describe(current: &Version, latest: &Version) -> String {
    if latest > current {
        format!("Omasium {latest} available (running {current}). Use “Open Omasium releases”.")
    } else {
        format!("Omasium {current} is up to date.")
    }
}

pub(super) fn check() -> Result<String, &'static str> {
    let agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(8)))
        .user_agent("omasium-update-check")
        .build()
        .new_agent();
    let mut response = agent
        .get(API)
        .call()
        .map_err(|_| "Could not check GitHub for updates. Try again later.")?;
    if response.status() != 200 {
        return Err("Unexpected response from GitHub. Try again later.");
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(512 * 1024)
        .read_to_vec()
        .map_err(|_| "Could not read the GitHub release.")?;
    let latest = latest_version(&bytes).ok_or("Could not verify the latest stable version.")?;
    let current = Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo version");
    Ok(describe(&current, &latest))
}

impl Shell {
    pub(super) fn check_updates(&mut self, cx: &mut Context<Self>) {
        if self.checking_updates {
            return;
        }
        self.checking_updates = true;
        self.show_timed_hint("Checking GitHub for updates…", Duration::from_secs(9), cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async { check() }).await;
            let _ = this.update(cx, |shell, cx| {
                shell.checking_updates = false;
                shell.show_timed_hint(
                    result.unwrap_or_else(str::to_owned),
                    Duration::from_secs(8),
                    cx,
                );
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accept_stable_tagged_releases() {
        let version = latest_version(
            br#"{"tag_name":"v0.10.0","draft":false,"prerelease":false,"html_url":"ignored"}"#,
        )
        .unwrap();
        let older = Version::new(0, 9, 3);
        assert!(describe(&older, &version).contains("0.10.0 available"));
        assert!(describe(&version, &version).contains("up to date"));
        assert!(describe(&version, &older).contains("up to date"));
        for bad in [
            "{}",
            "invalid",
            r#"{"tag_name":"v1.0.0","draft":true,"prerelease":false}"#,
            r#"{"tag_name":"v1.0.0","draft":false,"prerelease":true}"#,
            r#"{"tag_name":"v1.0.0-rc.2","draft":false,"prerelease":false}"#,
            r#"{"tag_name":"v1.0.0+build","draft":false,"prerelease":false}"#,
            r#"{"tag_name":"1.0.0","draft":false,"prerelease":false}"#,
        ] {
            assert!(latest_version(bad.as_bytes()).is_none(), "{bad}");
        }
    }
}
