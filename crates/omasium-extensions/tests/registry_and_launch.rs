use omasium_config::ExtensionsConfig;
use omasium_extensions::{
    CHROME_WEB_STORE_UPDATE_URL, ExtensionVersion, ExtensionsError, InstallSource,
    LaunchProfileKind, MAX_PINNED_EXTENSIONS, ProfileExtensionRegistry, SiteAccessMode,
    SyntheticZipEntry, UnpackLimits, UpdateAvailability, UpdateCheckRequest,
    build_signed_crx3_ecdsa, build_zip_bytes, evaluate_update_entry, parse_update_manifest_xml,
};
use std::fs;
use std::str::FromStr;
use tempfile::tempdir;

fn make_signed_extension(name: &str, version: &str, main_world_passkey: bool) -> (Vec<u8>, String) {
    let mut entries = Vec::new();
    let manifest = if main_world_passkey {
        entries.push(SyntheticZipEntry::file(
            "passkey_main.js",
            b"navigator.credentials.create = () => {};".to_vec(),
            true,
        ));
        format!(
            r#"{{
                "manifest_version": 3,
                "name": "{name}",
                "version": "{version}",
                "action": {{ "default_popup": "popup.html" }},
                "permissions": ["storage", "nativeMessaging"],
                "content_scripts": [{{
                    "matches": ["https://*/*"],
                    "js": ["passkey_main.js"],
                    "world": "MAIN"
                }}]
            }}"#
        )
    } else {
        format!(
            r#"{{
                "manifest_version": 3,
                "name": "{name}",
                "version": "{version}",
                "action": {{ "default_popup": "popup.html" }},
                "permissions": ["storage"]
            }}"#
        )
    };
    entries.push(SyntheticZipEntry::file(
        "manifest.json",
        manifest.into_bytes(),
        true,
    ));
    entries.push(SyntheticZipEntry::file(
        "popup.html",
        b"<!doctype html><div>Popup</div>".to_vec(),
        false,
    ));

    let zip = build_zip_bytes(&entries).unwrap();
    build_signed_crx3_ecdsa(&zip).unwrap()
}

#[test]
fn registry_persists_with_owner_only_permissions_and_enforces_max_two_pinned_slots() {
    let dir = tempdir().unwrap();
    let main_ext_dir = dir.path().join("profiles/Main/extensions");
    let mut reg = ProfileExtensionRegistry::open("Main", &main_ext_dir).unwrap();

    // Default: 0 pinned slots (zero top-bar clutter).
    assert_eq!(MAX_PINNED_EXTENSIONS, 2);
    assert!(reg.pinned_ids().is_empty());

    let (crx1, id1) = make_signed_extension("Ext One", "1.0.0", false);
    let (crx2, id2) = make_signed_extension("Ext Two", "1.0.0", false);
    let (crx3, id3) = make_signed_extension("Ext Three", "1.0.0", false);

    reg.install_crx3_bytes(
        &crx1,
        Some(&id1),
        InstallSource::CrxFile,
        &UnpackLimits::default(),
    )
    .unwrap();
    reg.install_crx3_bytes(
        &crx2,
        Some(&id2),
        InstallSource::CrxFile,
        &UnpackLimits::default(),
    )
    .unwrap();
    reg.install_crx3_bytes(
        &crx3,
        Some(&id3),
        InstallSource::CrxFile,
        &UnpackLimits::default(),
    )
    .unwrap();

    // Verify 0700 dir / 0600 extensions.json permissions on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&main_ext_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(reg.catalog_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    // Installing extensions NEVER auto-pins them (still 0 pinned by default).
    assert!(reg.pinned_ids().is_empty());

    // Pin 1st and 2nd extensions.
    assert_eq!(reg.pin(&id1).unwrap(), 1);
    assert_eq!(reg.pin(&id2).unwrap(), 2);
    // Re-pinning an already pinned extension is idempotent.
    assert_eq!(reg.pin(&id1).unwrap(), 1);
    assert_eq!(reg.pinned_ids(), &[id1.clone(), id2.clone()]);

    // Attempting to pin a 3rd MUST return PinnedLimitReached and NEVER silently evict!
    let err = reg.pin(&id3).unwrap_err();
    assert!(matches!(
        err,
        ExtensionsError::PinnedLimitReached { max: 2, ref current }
            if current == &[id1.clone(), id2.clone()]
    ));
    assert_eq!(reg.pinned_ids(), &[id1.clone(), id2.clone()]);

    // `pin_at_slot` with a 3rd extension also refuses silent eviction.
    let err = reg.pin_at_slot(&id3, 1).unwrap_err();
    assert!(matches!(
        err,
        ExtensionsError::PinnedLimitReached { max: 2, .. }
    ));
    assert_eq!(reg.pinned_ids(), &[id1.clone(), id2.clone()]);

    // Invalid slot numbers rejected cleanly.
    assert!(matches!(
        reg.pin_at_slot(&id1, 0),
        Err(ExtensionsError::InvalidPinSlot { slot: 0, max: 2 })
    ));
    assert!(matches!(
        reg.pin_at_slot(&id1, 3),
        Err(ExtensionsError::InvalidPinSlot { slot: 3, max: 2 })
    ));

    // Explicit slot replacement succeeds and reports the replaced ID.
    let replaced = reg.replace_pinned_slot(1, &id3).unwrap();
    assert_eq!(replaced, Some(id1.clone()));
    assert_eq!(reg.pinned_ids(), &[id3.clone(), id2.clone()]);

    // Config pins cannot exceed MAX_PINNED_EXTENSIONS even if config asks for 5.
    let overfull_cfg = ExtensionsConfig {
        max_topbar_pins: 5,
        pinned: vec![id1.clone(), id2.clone(), id3.clone()],
        ..ExtensionsConfig::default()
    };
    assert!(matches!(
        reg.apply_config_pins(&overfull_cfg),
        Err(ExtensionsError::PinnedLimitReached { max: 2, .. })
    ));

    // Persisted catalog reloads identically in a fresh registry instance.
    reg.set_site_access(
        &id3,
        SiteAccessMode::ThisSite,
        vec!["https://github.com/*".to_owned()],
    )
    .unwrap();
    let reloaded = ProfileExtensionRegistry::open("Main", &main_ext_dir).unwrap();
    assert_eq!(reloaded.pinned_ids(), &[id3.clone(), id2.clone()]);
    assert_eq!(
        reloaded.get(&id3).unwrap().site_access,
        SiteAccessMode::ThisSite
    );
    assert_eq!(
        reloaded.get(&id3).unwrap().popup_url(),
        Some(format!("chrome-extension://{id3}/popup.html"))
    );

    // Unpin + remove cleans up catalog and managed directory on disk.
    assert!(reg.unpin(&id2).unwrap());
    assert!(!reg.unpin(&id2).unwrap());
    reg.remove(&id3).unwrap();
    assert!(reg.pinned_ids().is_empty());
    assert!(!main_ext_dir.join(&id3).exists());
}

#[test]
fn cef_launch_plan_enforces_human_load_and_private_worker_zero_extensions() {
    let dir = tempdir().unwrap();
    let ext_dir = dir.path().join("profiles/Main/extensions");
    let mut reg = ProfileExtensionRegistry::open("Main", &ext_dir).unwrap();

    // Empty human profile -> disable_extensions = true.
    let empty_plan = reg.build_cef_launch_plan(LaunchProfileKind::Human).unwrap();
    assert!(empty_plan.disable_extensions);
    assert!(empty_plan.extension_dirs.is_empty());
    assert_eq!(empty_plan.cli_args(), vec!["--disable-extensions"]);

    let (crx_a, id_a) = make_signed_extension("Passkey One", "1.0.0", true);
    let (crx_b, id_b) = make_signed_extension("Passkey Two", "2.0.0", true);
    let (crx_c, id_c) = make_signed_extension("Disabled Ext", "1.0.0", false);

    reg.install_crx3_bytes(
        &crx_a,
        None,
        InstallSource::CrxFile,
        &UnpackLimits::default(),
    )
    .unwrap();
    reg.install_crx3_bytes(
        &crx_b,
        None,
        InstallSource::CrxFile,
        &UnpackLimits::default(),
    )
    .unwrap();
    reg.install_crx3_bytes(
        &crx_c,
        None,
        InstallSource::CrxFile,
        &UnpackLimits::default(),
    )
    .unwrap();

    reg.set_enabled(&id_c, false).unwrap();
    assert!(ext_dir.join(&id_c).join(".disabled").is_file());

    // Ordinary human profile loads only enabled extensions in deterministic ID order
    // AND surfaces the dual-passkey-extension conflict warning.
    let human_plan = reg.build_cef_launch_plan(LaunchProfileKind::Human).unwrap();
    assert!(!human_plan.disable_extensions);
    assert!(!human_plan.requires_empty_cache_path());
    assert_eq!(human_plan.extension_ids.len(), 2);
    assert!(!human_plan.extension_ids.contains(&id_c));
    assert!(human_plan.passkey_conflict.is_some());

    let mut expected_ids = vec![id_a.clone(), id_b.clone()];
    expected_ids.sort();
    assert_eq!(human_plan.extension_ids, expected_ids);

    let switches = human_plan.command_line_switches();
    assert_eq!(switches.len(), 2);
    assert_eq!(switches[0].0, "load-extension");
    assert_eq!(switches[1].0, "disable-extensions-except");
    assert_eq!(switches[0].1, switches[1].1);
    let csv = switches[0].1.as_deref().unwrap();
    assert!(csv.contains(&id_a));
    assert!(csv.contains(&id_b));
    assert!(!csv.contains(&id_c));

    // HARD SECURITY INVARIANT: Private/Incognito profile ALWAYS has 0 extensions + disable_extensions=true.
    let private_plan = reg
        .build_cef_launch_plan(LaunchProfileKind::Private)
        .unwrap();
    assert!(private_plan.disable_extensions);
    assert!(private_plan.extension_dirs.is_empty());
    assert!(private_plan.extension_ids.is_empty());
    assert!(private_plan.requires_empty_cache_path());
    assert!(private_plan.passkey_conflict.is_none());
    assert_eq!(private_plan.cli_args(), vec!["--disable-extensions"]);

    // HARD SECURITY INVARIANT: Confined agent worker profile ALWAYS has 0 extensions + disable_extensions=true.
    let worker_plan = reg
        .build_cef_launch_plan(LaunchProfileKind::AgentWorker)
        .unwrap();
    assert!(worker_plan.disable_extensions);
    assert!(worker_plan.extension_dirs.is_empty());
    assert!(worker_plan.extension_ids.is_empty());
    assert!(!worker_plan.requires_empty_cache_path());
    assert!(worker_plan.passkey_conflict.is_none());
    assert_eq!(worker_plan.cli_args(), vec!["--disable-extensions"]);
}

#[test]
fn offline_update_manifest_request_xml_parsing_and_version_comparison() {
    // Version normalization & numeric ordering.
    let v12 = ExtensionVersion::from_str("1.2").unwrap();
    let v1200 = ExtensionVersion::from_str("1.2.0.0").unwrap();
    let v129 = ExtensionVersion::from_str("1.2.9").unwrap();
    let v1100 = ExtensionVersion::from_str("1.10.0").unwrap();
    assert_eq!(v12, v1200);
    assert!(v1100 > v129);
    assert!(v129 > v12);
    assert!(ExtensionVersion::from_str("1.2.3.4.5").is_err());
    assert!(ExtensionVersion::from_str("1.beta").is_err());

    // Zero-cookie Chrome Web Store request descriptor.
    let ext_id = "aeblfdkhhhdcdjpifhhbdiojplfjncoa";
    let req = UpdateCheckRequest::new(
        ext_id,
        "8.10.40.0",
        None,
        Some("158.0.8127.108"),
        Some("\"etag-abc\"".to_owned()),
    )
    .unwrap();
    assert!(!req.send_cookies);
    assert_eq!(req.endpoint_url, CHROME_WEB_STORE_UPDATE_URL);
    assert!(req.request_url.contains("response=updatecheck"));
    assert!(req.request_url.contains("acceptformat=crx3"));
    assert!(req.request_url.contains("prodversion=158.0.8127.108"));
    assert_eq!(req.if_none_match.as_deref(), Some("\"etag-abc\""));

    // Reject insecure HTTP update URLs.
    assert!(matches!(
        UpdateCheckRequest::new(
            ext_id,
            "1.0.0",
            Some("http://insecure.example/update.xml"),
            None,
            None
        ),
        Err(ExtensionsError::InvalidUpdateManifest { .. })
    ));

    // Parse Omaha `<gupdate>` XML and evaluate updates offline.
    let xml = r#"<?xml version='1.0' encoding='UTF-8'?>
        <gupdate xmlns='http://www.google.com/update2/response' protocol='2.0'>
          <app appid='aeblfdkhhhdcdjpifhhbdiojplfjncoa' status='ok'>
            <updatecheck
              codebase='https://clients2.googleusercontent.com/crx/blobs/1p.crx'
              version='8.10.42.1'
              hash_sha256='deadbeef'
              prodversionmin='120.0.0.0'
              status='ok'/>
          </app>
          <app appid='nngceckbapebfimnlniiiahkandclblb' status='ok'>
            <updatecheck status='noupdate'/>
          </app>
        </gupdate>"#;

    let entries = parse_update_manifest_xml(xml).unwrap();
    assert_eq!(entries.len(), 2);

    let older = ExtensionVersion::from_str("8.10.40.0").unwrap();
    let avail = evaluate_update_entry(&older, &entries[0]).unwrap();
    assert_eq!(
        avail,
        UpdateAvailability::UpdateAvailable {
            current_version: "8.10.40.0".to_owned(),
            available_version: "8.10.42.1".to_owned(),
            codebase_url: "https://clients2.googleusercontent.com/crx/blobs/1p.crx".to_owned(),
            hash_sha256: Some("deadbeef".to_owned()),
            prod_version_min: Some("120.0.0.0".to_owned()),
        }
    );

    let current = ExtensionVersion::from_str("8.10.42.1").unwrap();
    assert!(matches!(
        evaluate_update_entry(&current, &entries[0]).unwrap(),
        UpdateAvailability::UpToDate { .. }
    ));

    assert_eq!(
        evaluate_update_entry(&current, &entries[1]).unwrap(),
        UpdateAvailability::NoUpdate {
            status: "noupdate".to_owned()
        }
    );
}

#[test]
fn limit_xml_namespace_declarations() {
    let declarations = (0..256)
        .map(|i| format!(" xmlns:p{i}='urn:{i}'"))
        .collect::<String>();
    let bytes = " ".repeat(1024 * 1024 - "<gupdate/>".len());
    let nodes = "<x/>".repeat(9998);
    for (accepted, refused) in [
        (
            format!("<gupdate{declarations}/>"),
            format!("<gupdate{declarations} xmlns:q='q'/>"),
        ),
        (format!("<gupdate{bytes}/>"), format!("<gupdate{bytes} />")),
        (
            format!("<gupdate>{nodes}</gupdate>"),
            format!("<gupdate>{nodes}<x/></gupdate>"),
        ),
    ] {
        assert!(parse_update_manifest_xml(&accepted).is_ok());
        assert!(matches!(
            parse_update_manifest_xml(&refused),
            Err(ExtensionsError::InvalidUpdateManifest { .. })
        ));
    }
}
