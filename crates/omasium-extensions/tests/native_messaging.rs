use omasium_extensions::{
    BrokenBinaryReason, NativeHostSourceTier, NativeMessagingSources, ProjectionAction,
    project_native_messaging_hosts, target_dir_for_root_cache,
};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn write_executable(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn write_non_executable(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, "not executable").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

fn write_host_manifest(dir: &Path, filename: &str, name: &str, binary_path: &Path, ext_id: &str) {
    fs::create_dir_all(dir).unwrap();
    let json = serde_json::json!({
        "name": name,
        "description": format!("Test native host {name}"),
        "path": binary_path.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{ext_id}/")]
    });
    fs::write(
        dir.join(filename),
        serde_json::to_string_pretty(&json).unwrap(),
    )
    .unwrap();
}

#[test]
fn projects_with_strict_precedence_and_cleans_up_stale_and_dangling_symlinks() {
    let dir = tempdir().unwrap();
    let config_root = dir.path().join("config");
    let etc_root = dir.path().join("etc");
    let root_cache = dir.path().join("cef-root-cache");

    let omasium_user_dir = config_root.join("omasium/native-messaging-hosts");
    let chromium_user_dir = config_root.join("chromium/NativeMessagingHosts");
    let system_chromium_dir = etc_root.join("chromium/native-messaging-hosts");
    let system_chrome_dir = etc_root.join("opt/chrome/native-messaging-hosts");

    let bin_omasium = dir.path().join("bin/keepassxc-omasium");
    let bin_chromium = dir.path().join("bin/keepassxc-chromium");
    let bin_system = dir.path().join("bin/keepassxc-system");
    let bin_1p = dir.path().join("bin/1password-host");
    write_executable(&bin_omasium);
    write_executable(&bin_chromium);
    write_executable(&bin_system);
    write_executable(&bin_1p);

    let kpx_id = "oboonakemofpalcgghocfoadofidjkkk";
    let op_id = "aeblfdkhhhdcdjpifhhbdiojplfjncoa";

    // Same host name in all 3 precedence tiers: OmasiumUser > ChromiumUser > System.
    write_host_manifest(
        &omasium_user_dir,
        "org.keepassxc.keepassxc_browser.json",
        "org.keepassxc.keepassxc_browser",
        &bin_omasium,
        kpx_id,
    );
    write_host_manifest(
        &chromium_user_dir,
        "org.keepassxc.keepassxc_browser.json",
        "org.keepassxc.keepassxc_browser",
        &bin_chromium,
        kpx_id,
    );
    write_host_manifest(
        &system_chromium_dir,
        "org.keepassxc.keepassxc_browser.json",
        "org.keepassxc.keepassxc_browser",
        &bin_system,
        kpx_id,
    );
    // System-only host in `/etc/opt/chrome/native-messaging-hosts`.
    write_host_manifest(
        &system_chrome_dir,
        "com.1password.1password.json",
        "com.1password.1password",
        &bin_1p,
        op_id,
    );

    // Pre-seed a dangling symlink AND a manual regular JSON file inside `<root_cache>/NativeMessagingHosts`.
    let target_dir = target_dir_for_root_cache(&root_cache);
    fs::create_dir_all(&target_dir).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        dir.path().join("does-not-exist/old.json"),
        target_dir.join("com.stale.dangling.json"),
    )
    .unwrap();
    let manual_file = target_dir.join("com.user.manual.json");
    fs::write(&manual_file, "{}").unwrap();

    let sources = NativeMessagingSources::from_roots(&config_root, &etc_root, true);

    // Run 1: Omasium user wins for KeePassXC; System wins for 1Password; dangling symlink cleaned.
    let audit1 = project_native_messaging_hosts(&root_cache, &sources).unwrap();
    assert_eq!(audit1.projected.len(), 2);
    assert_eq!(audit1.shadowed.len(), 2);
    assert!(audit1.broken_binaries.is_empty());
    assert!(audit1.invalid_manifests.is_empty());
    assert_eq!(
        audit1.removed_stale_symlinks,
        vec![target_dir.join("com.stale.dangling.json")]
    );
    assert!(!target_dir.join("com.stale.dangling.json").exists());
    // Manual regular file is untouched.
    assert!(manual_file.is_file());

    let kpx = audit1
        .projected_host("org.keepassxc.keepassxc_browser")
        .unwrap();
    assert_eq!(kpx.source_tier, NativeHostSourceTier::OmasiumUser);
    assert_eq!(kpx.known_manager.as_deref(), Some("KeePassXC"));
    assert_eq!(kpx.action, ProjectionAction::Created);
    assert_eq!(
        fs::read_link(&kpx.symlink_path).unwrap(),
        omasium_user_dir.join("org.keepassxc.keepassxc_browser.json")
    );

    let op = audit1.projected_host("com.1password.1password").unwrap();
    assert_eq!(op.source_tier, NativeHostSourceTier::System);
    assert_eq!(op.known_manager.as_deref(), Some("1Password Desktop"));

    // Run 2 (idempotent): unchanged actions.
    let audit2 = project_native_messaging_hosts(&root_cache, &sources).unwrap();
    assert_eq!(
        audit2
            .projected_host("org.keepassxc.keepassxc_browser")
            .unwrap()
            .action,
        ProjectionAction::Unchanged
    );

    // Run 3: Remove Omasium user override -> Chromium user takes precedence (`Updated`).
    fs::remove_file(omasium_user_dir.join("org.keepassxc.keepassxc_browser.json")).unwrap();
    let audit3 = project_native_messaging_hosts(&root_cache, &sources).unwrap();
    let kpx3 = audit3
        .projected_host("org.keepassxc.keepassxc_browser")
        .unwrap();
    assert_eq!(kpx3.source_tier, NativeHostSourceTier::ChromiumUser);
    assert_eq!(kpx3.action, ProjectionAction::Updated);
    assert_eq!(
        fs::read_link(&kpx3.symlink_path).unwrap(),
        chromium_user_dir.join("org.keepassxc.keepassxc_browser.json")
    );

    // Run 4: Disable Chromium fallback -> System takes precedence.
    let sources_no_chromium = NativeMessagingSources::from_roots(&config_root, &etc_root, false);
    let audit4 = project_native_messaging_hosts(&root_cache, &sources_no_chromium).unwrap();
    let kpx4 = audit4
        .projected_host("org.keepassxc.keepassxc_browser")
        .unwrap();
    assert_eq!(kpx4.source_tier, NativeHostSourceTier::System);
    assert_eq!(kpx4.action, ProjectionAction::Updated);

    // Run 5: Remove system 1Password manifest -> previously projected symlink is cleaned up!
    fs::remove_file(system_chrome_dir.join("com.1password.1password.json")).unwrap();
    let audit5 = project_native_messaging_hosts(&root_cache, &sources_no_chromium).unwrap();
    assert!(audit5.projected_host("com.1password.1password").is_none());
    assert_eq!(
        audit5.removed_stale_symlinks,
        vec![target_dir.join("com.1password.1password.json")]
    );
    assert!(fs::symlink_metadata(target_dir.join("com.1password.1password.json")).is_err());
}

#[test]
fn diagnoses_broken_binaries_invalid_manifests_and_preserves_manual_conflicts() {
    let dir = tempdir().unwrap();
    let config_root = dir.path().join("config");
    let etc_root = dir.path().join("etc");
    let root_cache = dir.path().join("cef-root-cache");
    let user_dir = config_root.join("omasium/native-messaging-hosts");

    let ext_id = "nngceckbapebfimnlniiiahkandclblb";
    let missing_bin = dir.path().join("bin/missing-host");
    let non_exec_bin = dir.path().join("bin/non-exec-host");
    let dir_bin = dir.path().join("bin/not-a-file");
    let valid_bin = dir.path().join("bin/valid-host");

    write_non_executable(&non_exec_bin);
    fs::create_dir_all(&dir_bin).unwrap();
    write_executable(&valid_bin);

    // 1. Broken binaries: missing, non-executable, directory, relative path.
    write_host_manifest(
        &user_dir,
        "com.test.missing.json",
        "com.test.missing",
        &missing_bin,
        ext_id,
    );
    write_host_manifest(
        &user_dir,
        "com.test.noexec.json",
        "com.test.noexec",
        &non_exec_bin,
        ext_id,
    );
    write_host_manifest(
        &user_dir,
        "com.test.isdir.json",
        "com.test.isdir",
        &dir_bin,
        ext_id,
    );
    write_host_manifest(
        &user_dir,
        "com.test.relative.json",
        "com.test.relative",
        Path::new("relative/host-bin"),
        ext_id,
    );

    // 2. Invalid manifests: non-stdio type, invalid allowed_origin, bad host name.
    fs::write(
        user_dir.join("bad_type.json"),
        serde_json::json!({
            "name": "com.test.bad_type",
            "description": "Wrong type",
            "path": valid_bin.to_string_lossy(),
            "type": "socket",
            "allowed_origins": [format!("chrome-extension://{ext_id}/")]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        user_dir.join("bad_origin.json"),
        serde_json::json!({
            "name": "com.test.bad_origin",
            "description": "Bad origin",
            "path": valid_bin.to_string_lossy(),
            "type": "stdio",
            "allowed_origins": ["https://evil.example/"]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(user_dir.join("corrupt.json"), "{ not json").unwrap();

    // 3. Valid host colliding with a pre-existing regular file in target_dir.
    write_host_manifest(
        &user_dir,
        "com.8bit.bitwarden.json",
        "com.8bit.bitwarden",
        &valid_bin,
        ext_id,
    );
    let target_dir = target_dir_for_root_cache(&root_cache);
    fs::create_dir_all(&target_dir).unwrap();
    let manual_collision = target_dir.join("com.8bit.bitwarden.json");
    fs::write(&manual_collision, "{\"manual\":true}").unwrap();

    let sources = NativeMessagingSources::from_roots(&config_root, &etc_root, false);
    let audit = project_native_messaging_hosts(&root_cache, &sources).unwrap();

    assert!(!audit.is_healthy());
    assert!(audit.projected.is_empty());
    assert_eq!(audit.broken_binaries.len(), 4);
    assert_eq!(audit.invalid_manifests.len(), 3);
    assert_eq!(audit.preserved_manual_files, vec![manual_collision.clone()]);
    assert_eq!(
        fs::read_to_string(&manual_collision).unwrap(),
        "{\"manual\":true}"
    );

    let reason_for = |name: &str| {
        audit
            .broken_binaries
            .iter()
            .find(|b| b.host_name == name)
            .map(|b| b.reason)
    };
    assert_eq!(
        reason_for("com.test.missing"),
        Some(BrokenBinaryReason::Missing)
    );
    assert_eq!(
        reason_for("com.test.noexec"),
        Some(BrokenBinaryReason::NotExecutable)
    );
    assert_eq!(
        reason_for("com.test.isdir"),
        Some(BrokenBinaryReason::NotAFile)
    );
    assert_eq!(
        reason_for("com.test.relative"),
        Some(BrokenBinaryReason::RelativePath)
    );

    let summary = audit.format_summary();
    assert!(summary.contains("broken binaries: 4"));
    assert!(summary.contains("invalid manifests: 3"));
}
