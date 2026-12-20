use omasium_broker::CallerIdentity;
use omasium_config::VaultConfig;
use omasium_protocol::ActionStatus;
use omasium_vault::{
    AutofillContext, AutofillDecision, BackendAvailability, ClipboardAutoClear, CommittedOrigin,
    FrameOriginCheck, KeePassXcBackend, MatchStrength, MockVaultBackend, OriginMatchPolicy,
    OriginMatcher, PasskeyCheckPaths, PasskeyReadiness, SecretString, VaultBackend,
    VaultBackendKind, VaultBridge, VaultCredential, VaultError, VaultSetupPaths,
    evaluate_onepassword_allowlist, inspect_passkey_environment, inspect_vault_setup,
    parse_keepassxc_show_output, parse_op_item_detail_json, parse_op_item_list_json,
    parse_pass_entry, parse_rbw_list_tsv, parse_rbw_raw_item_json, registrable_domain_for_host,
    require_vault_owner_access, scan_passkey_extension_conflicts,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tempfile::TempDir;

#[test]
fn origin_matcher_enforces_exact_etld_plus_one_and_blocks_downgrades_and_spoofs() {
    assert_eq!(registrable_domain_for_host("app.github.com"), "github.com");
    assert_eq!(
        registrable_domain_for_host("evil.github.io"),
        "evil.github.io"
    );
    assert_eq!(
        registrable_domain_for_host("victim.github.io"),
        "victim.github.io"
    );
    assert_eq!(registrable_domain_for_host("bank.co.uk"), "bank.co.uk");
    assert_eq!(registrable_domain_for_host("evil.co.uk"), "evil.co.uk");
    assert_eq!(registrable_domain_for_host("127.0.0.1"), "127.0.0.1");
    assert_eq!(registrable_domain_for_host("localhost"), "localhost");

    let matcher = OriginMatcher::new(OriginMatchPolicy::ExactRegistrableDomain);
    let exact_matcher = OriginMatcher::new(OriginMatchPolicy::ExactOrigin);

    let github = CommittedOrigin::parse("https://github.com/login").unwrap();
    assert_eq!(github.as_origin_string(), "https://github.com");

    // Exact origin beats same eTLD+1 subdomain.
    assert_eq!(
        matcher.match_candidate_url(&github, "https://github.com/session"),
        Some(MatchStrength::ExactOrigin)
    );
    assert_eq!(
        matcher.match_candidate_url(&github, "https://gist.github.com/"),
        Some(MatchStrength::ExactRegistrableDomain)
    );
    assert_eq!(
        exact_matcher.match_candidate_url(&github, "https://gist.github.com/"),
        None
    );

    // Spoofed lookalike hosts MUST NEVER match.
    for spoof in [
        "https://evil-github.com",
        "https://github.com.evil.net",
        "https://notgithub.com",
        "https://github.com:8443",
        "javascript:alert(1)",
        "data:text/html,login",
    ] {
        assert_eq!(
            matcher.match_candidate_url(&github, spoof),
            None,
            "spoof candidate '{spoof}' must never match"
        );
    }

    // Multi-label public suffix isolation: evil.github.io MUST NEVER match victim.github.io.
    let victim_pages = CommittedOrigin::parse("https://victim.github.io/app").unwrap();
    assert_eq!(
        matcher.match_candidate_url(&victim_pages, "https://evil.github.io/login"),
        None
    );
    assert_eq!(
        matcher.match_candidate_url(&victim_pages, "https://sub.victim.github.io/login"),
        Some(MatchStrength::ExactRegistrableDomain)
    );

    // HTTPS -> HTTP downgrade MUST NEVER match!
    let http_github = CommittedOrigin::parse("http://github.com/login").unwrap();
    assert_eq!(
        matcher.match_candidate_url(&http_github, "https://github.com"),
        None
    );
    assert_eq!(
        matcher.match_candidate_url(&http_github, "github.com"),
        None
    );

    // Loopback HTTP dev server matches explicit localhost cleanly.
    let local_dev = CommittedOrigin::parse("http://localhost:3000/login").unwrap();
    assert_eq!(
        matcher.match_candidate_url(&local_dev, "http://localhost:3000"),
        Some(MatchStrength::ExactOrigin)
    );
    assert_eq!(
        matcher.match_candidate_url(&local_dev, "http://localhost:4000"),
        None
    );

    // Non-http(s) committed origins are rejected.
    assert!(CommittedOrigin::parse("file:///etc/passwd").is_err());
    assert!(CommittedOrigin::parse("javascript:void(0)").is_err());
}

#[test]
fn vault_bridge_blocks_cross_origin_iframes_filters_credentials_and_handles_totp() {
    let backend = MockVaultBackend::new()
        .with_kind(VaultBackendKind::Bitwarden)
        .with_credential(VaultCredential {
            item_id: "item-gh-exact".to_owned(),
            title: "GitHub Main".to_owned(),
            username: "alice".to_owned(),
            password: SecretString::new("super-secret-gh-pass"),
            origins: vec!["https://github.com/login".to_owned()],
            has_totp: true,
            vault_name: Some("Personal".to_owned()),
        })
        .with_credential(VaultCredential {
            item_id: "item-gh-sub".to_owned(),
            title: "GitHub Gist".to_owned(),
            username: "alice-gist".to_owned(),
            password: SecretString::new("gist-secret"),
            origins: vec!["https://gist.github.com".to_owned()],
            has_totp: false,
            vault_name: Some("Personal".to_owned()),
        })
        .with_credential(VaultCredential {
            item_id: "item-evil".to_owned(),
            title: "Phishing Site".to_owned(),
            username: "victim".to_owned(),
            password: SecretString::new("evil-pass"),
            origins: vec!["https://github.com.evil.example".to_owned()],
            has_totp: false,
            vault_name: None,
        })
        .with_credential(VaultCredential {
            item_id: "item-sso".to_owned(),
            title: "SSO Provider".to_owned(),
            username: "alice@corp.example".to_owned(),
            password: SecretString::new("sso-only-secret"),
            origins: vec!["https://sso.partner.example".to_owned()],
            has_totp: true,
            vault_name: Some("Work".to_owned()),
        })
        .with_totp("item-gh-exact", "482910");

    let cfg = VaultConfig {
        backend: VaultBackendKind::Bitwarden,
        trigger: "Ctrl+Shift+\\".to_owned(),
        clear_clipboard_secs: 45,
    };
    let bridge = VaultBridge::new(backend, OriginMatcher::default(), &cfg);

    let github = CommittedOrigin::parse("https://github.com/login").unwrap();
    let sso_iframe = CommittedOrigin::parse("https://sso.partner.example/embed").unwrap();

    // 1. Top-level exact origin matches and ranks ExactOrigin before ExactRegistrableDomain,
    //    excluding `github.com.evil.example` and `sso.partner.example`!
    let ctx = AutofillContext::owner_top_level("Main", github.clone());
    let decision = bridge.evaluate_autofill(&ctx).unwrap();
    match decision {
        AutofillDecision::Ready {
            committed_origin,
            profile_name,
            matches,
            clipboard_clear,
        } => {
            assert_eq!(committed_origin, github);
            assert_eq!(profile_name, "Main");
            assert_eq!(clipboard_clear.clear_after_secs, 45);
            assert_eq!(clipboard_clear.deadline_ms(1_000), Some(46_000));
            assert_eq!(matches.len(), 2);
            assert_eq!(matches[0].credential.item_id, "item-gh-exact");
            assert_eq!(matches[0].match_strength, MatchStrength::ExactOrigin);
            assert_eq!(matches[1].credential.item_id, "item-gh-sub");
            assert_eq!(
                matches[1].match_strength,
                MatchStrength::ExactRegistrableDomain
            );

            // Secrets must NEVER appear in Debug formatting!
            let dbg = format!("{:?}", matches[0].credential);
            assert!(dbg.contains("[REDACTED]"));
            assert!(!dbg.contains("super-secret-gh-pass"));
        }
        other => panic!("expected Ready, got {other:?}"),
    }

    // 2. Same-origin iframe is allowed cleanly.
    let same_iframe_ctx = AutofillContext::owner_top_level("Main", github.clone())
        .with_iframe(CommittedOrigin::parse("https://github.com/frame").unwrap());
    assert!(matches!(
        bridge.matcher().evaluate_frame(
            &same_iframe_ctx.top_level_origin,
            same_iframe_ctx.focused_frame_origin.as_ref()
        ),
        FrameOriginCheck::SameOrigin { .. }
    ));
    assert!(matches!(
        bridge.evaluate_autofill(&same_iframe_ctx).unwrap(),
        AutofillDecision::Ready { .. }
    ));

    // 3. Cross-origin iframe MUST refuse silent autofill with CrossOriginMismatchWarning!
    let cross_ctx =
        AutofillContext::owner_top_level("Main", github.clone()).with_iframe(sso_iframe.clone());
    let cross_decision = bridge.evaluate_autofill(&cross_ctx).unwrap();
    match cross_decision {
        AutofillDecision::CrossOriginMismatchWarning {
            top_level_origin,
            iframe_origin,
            same_registrable_domain,
            requires_explicit_confirmation,
            ..
        } => {
            assert_eq!(top_level_origin, github);
            assert_eq!(iframe_origin, sso_iframe);
            assert!(!same_registrable_domain);
            assert!(requires_explicit_confirmation);
        }
        other => panic!("expected CrossOriginMismatchWarning, got {other:?}"),
    }

    // TOTP is also refused for unconfirmed cross-origin iframe.
    assert!(bridge.fetch_totp(&cross_ctx, "item-gh-exact").is_err());

    // 4. After explicit human confirmation on the mismatch warning, ONLY the iframe's own
    //    origin credentials (`sso.partner.example`) are returned — NEVER GitHub's credentials!
    let confirmed_cross = cross_ctx.with_cross_origin_confirmed(true);
    match bridge.evaluate_autofill(&confirmed_cross).unwrap() {
        AutofillDecision::Ready {
            committed_origin,
            matches,
            ..
        } => {
            assert_eq!(committed_origin, sso_iframe);
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].credential.item_id, "item-sso");
        }
        other => panic!("expected iframe-scoped Ready, got {other:?}"),
    }

    // 5. TOTP retrieval attaches configured clipboard auto-clear timer and redacts Debug.
    let totp = bridge.fetch_totp(&ctx, "item-gh-exact").unwrap().unwrap();
    assert_eq!(totp.code.expose_secret(), "482910");
    assert_eq!(totp.clipboard_clear.clear_after_secs, 45);
    let totp_dbg = format!("{totp:?}");
    assert!(totp_dbg.contains("[REDACTED]"));
    assert!(!totp_dbg.contains("482910"));

    // ClipboardAutoClear with 0 disables deadline cleanly.
    let no_clear = ClipboardAutoClear {
        clear_after_secs: 0,
        trigger: "Ctrl+Shift+\\".to_owned(),
    };
    assert_eq!(no_clear.deadline_ms(1_000), None);
}

#[test]
fn vault_bridge_enforces_owner_only_and_private_window_policies() {
    let backend = MockVaultBackend::new().with_credential(VaultCredential {
        item_id: "item-1".to_owned(),
        title: "Example".to_owned(),
        username: "user".to_owned(),
        password: SecretString::new("pw"),
        origins: vec!["https://example.com".to_owned()],
        has_totp: false,
        vault_name: None,
    });
    let bridge = VaultBridge::with_defaults(backend);
    let origin = CommittedOrigin::parse("https://example.com").unwrap();

    // External clients, OrganizeGrant, and Loan callers are strictly denied.
    for caller in [
        CallerIdentity::ExternalClient {
            session_id: "s1".to_owned(),
            client_id: "codex".to_owned(),
        },
        CallerIdentity::OrganizeGrant {
            grant_id: "g1".to_owned(),
            label: "org".to_owned(),
        },
        CallerIdentity::Loan {
            loan_id: "l1".to_owned(),
        },
    ] {
        assert!(matches!(
            require_vault_owner_access(&caller),
            Err(VaultError::OwnerOnlyDenied { .. })
        ));
        let ctx = AutofillContext::owner_top_level("Main", origin.clone()).with_caller(caller);
        let err = bridge.evaluate_autofill(&ctx).unwrap_err();
        assert!(matches!(err, VaultError::OwnerOnlyDenied { .. }));
        assert_eq!(err.to_action_status(), ActionStatus::Denied);
    }

    // Private window is disabled by default unless explicitly opted in.
    let priv_disabled =
        AutofillContext::owner_top_level("Main", origin.clone()).with_private(true, false);
    assert!(matches!(
        bridge.evaluate_autofill(&priv_disabled),
        Err(VaultError::PrivateWindowDisabled)
    ));
    let priv_allowed = AutofillContext::owner_top_level("Main", origin).with_private(true, true);
    assert!(matches!(
        bridge.evaluate_autofill(&priv_allowed).unwrap(),
        AutofillDecision::Ready { .. }
    ));

    // Locked backend returns BackendLocked (`ActionStatus::Denied`).
    let locked_bridge = VaultBridge::with_defaults(MockVaultBackend::new().with_locked(true));
    assert_eq!(
        locked_bridge.backend().status().availability,
        BackendAvailability::Locked
    );
    let err = locked_bridge
        .evaluate_autofill(&AutofillContext::owner_top_level(
            "Main",
            CommittedOrigin::parse("https://example.com").unwrap(),
        ))
        .unwrap_err();
    assert!(matches!(err, VaultError::BackendLocked { .. }));
    assert_eq!(err.to_action_status(), ActionStatus::Denied);
}

#[test]
fn vault_cli_parsers_handle_op_rbw_keepassxc_and_pass_formats() {
    // 1Password `op` JSON
    let op_list = parse_op_item_list_json(
        r#"[{"id":"abc","title":"GitHub","vault":{"name":"Dev"},"urls":[{"href":"https://github.com/login"}]}]"#,
    )
    .unwrap();
    assert_eq!(op_list.len(), 1);
    assert_eq!(op_list[0].urls, vec!["https://github.com/login"]);

    let op_detail = parse_op_item_detail_json(
        r#"{
            "id":"abc",
            "title":"GitHub",
            "vault":{"name":"Dev"},
            "urls":[{"href":"https://github.com/login"}],
            "fields":[
                {"purpose":"USERNAME","value":"alice"},
                {"purpose":"PASSWORD","value":"op-pw"},
                {"type":"OTP","totp":"123456"}
            ]
        }"#,
    )
    .unwrap()
    .unwrap();
    assert_eq!(op_detail.username, "alice");
    assert_eq!(op_detail.password.expose_secret(), "op-pw");
    assert!(op_detail.has_totp);

    // Bitwarden `rbw` TSV + raw JSON
    let rbw_rows = parse_rbw_list_tsv("id-1\tGitHub\talice\tDev\nid-2\tDocs\tbob\t\n");
    assert_eq!(rbw_rows.len(), 2);
    assert_eq!(rbw_rows[0].folder.as_deref(), Some("Dev"));
    assert_eq!(rbw_rows[1].folder, None);

    let rbw_item = parse_rbw_raw_item_json(
        r#"{
            "id":"id-1",
            "name":"GitHub",
            "folder":"Dev",
            "data":{
                "username":"alice",
                "password":"rbw-secret",
                "totp":"JBSWY3DPEHPK3PXP",
                "uris":[{"uri":"https://github.com"}]
            }
        }"#,
    )
    .unwrap()
    .unwrap();
    assert_eq!(rbw_item.username, "alice");
    assert_eq!(rbw_item.password.expose_secret(), "rbw-secret");
    assert!(rbw_item.has_totp);
    assert_eq!(rbw_item.origins, vec!["https://github.com"]);

    // KeePassXC show output + socket probe
    let kp = parse_keepassxc_show_output(
        "Dev/GitHub",
        "Title: GitHub\nUserName: alice\nPassword: kp-pw\nURL: https://github.com\nTOTP: 654321\n",
    )
    .unwrap();
    assert_eq!(kp.username, "alice");
    assert_eq!(kp.password.expose_secret(), "kp-pw");
    assert!(kp.has_totp);

    let tmp = TempDir::new().unwrap();
    let fake_sock = tmp.path().join("org.keepassxc.KeePassXC.BrowserServer");
    fs::write(&fake_sock, b"").unwrap();
    let kp_backend = KeePassXcBackend::new().with_proxy_socket(&fake_sock);
    assert_eq!(kp_backend.detect_proxy_socket(), Some(fake_sock));
    assert_eq!(kp_backend.status().availability, BackendAvailability::Ready);

    // Unix `pass` / `gopass` multi-line format
    let pass_entry = parse_pass_entry(
        "github.com/alice",
        "gpg-pass-line1\nusername: alice-gh\nurl: https://github.com/login\notpauth://totp/GitHub:alice?secret=ABC\n",
    )
    .unwrap();
    assert_eq!(pass_entry.username, "alice-gh");
    assert_eq!(pass_entry.password.expose_secret(), "gpg-pass-line1");
    assert_eq!(pass_entry.origins, vec!["https://github.com/login"]);
    assert!(pass_entry.has_totp);
}

#[test]
fn setup_vault_diagnostics_inspect_native_hosts_1password_allowlist_and_clis_readonly() {
    let tmp = TempDir::new().unwrap();
    let omasium_hosts = tmp.path().join("omasium-hosts");
    let chromium_hosts = tmp.path().join("chromium-hosts");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&omasium_hosts).unwrap();
    fs::create_dir_all(&chromium_hosts).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    // Create fake executable vault CLIs + native host binary.
    let fake_rbw = bin_dir.join("rbw");
    let fake_kp_proxy = bin_dir.join("keepassxc-proxy");
    fs::write(&fake_rbw, "#!/bin/sh\n").unwrap();
    fs::write(&fake_kp_proxy, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&fake_rbw, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&fake_kp_proxy, fs::Permissions::from_mode(0o755)).unwrap();

    // Valid KeePassXC manifest in Chromium fallback dir.
    fs::write(
        chromium_hosts.join("org.keepassxc.keepassxc_browser.json"),
        format!(
            r#"{{
                "name": "org.keepassxc.keepassxc_browser",
                "description": "KeePassXC proxy",
                "path": "{}",
                "type": "stdio",
                "allowed_origins": ["chrome-extension://oboonakemofpalcgghocfoadofidjkkk/"]
            }}"#,
            fake_kp_proxy.display()
        ),
    )
    .unwrap();

    // Malformed manifest in Omasium user dir.
    fs::write(omasium_hosts.join("broken.json"), "{not-json").unwrap();

    // Allowlist file present on disk with wrong owner (current non-root user) and mode 0644,
    // missing `omasium-cef`.
    let allowlist_path = tmp.path().join("custom_allowed_browsers");
    fs::write(&allowlist_path, "# comment\nomasium\n").unwrap();
    fs::set_permissions(&allowlist_path, fs::Permissions::from_mode(0o644)).unwrap();

    let paths = VaultSetupPaths {
        omasium_native_hosts_dir: omasium_hosts,
        system_native_hosts_dir: tmp.path().join("missing-sys"),
        chromium_native_hosts_dir: chromium_hosts,
        read_chromium_native_hosts: true,
        onepassword_allowlist_path: allowlist_path.clone(),
        search_path_dirs: vec![bin_dir],
    };

    let report = inspect_vault_setup(&paths);
    assert!(report.read_only);
    assert_eq!(report.native_messaging_dirs.len(), 3);
    assert_eq!(report.native_messaging_dirs[0].manifests.len(), 1);
    assert!(!report.native_messaging_dirs[0].manifests[0].valid);
    assert_eq!(report.native_messaging_dirs[2].manifests.len(), 1);
    assert!(report.native_messaging_dirs[2].manifests[0].valid);
    assert!(report.native_messaging_dirs[2].manifests[0].host_binary_executable);
    assert_eq!(
        report.native_messaging_dirs[2].manifests[0]
            .known_manager
            .as_deref(),
        Some("KeePassXC")
    );

    assert!(report.onepassword_allowlist.exists);
    assert!(report.onepassword_allowlist.has_omasium_entry);
    assert!(!report.onepassword_allowlist.has_omasium_cef_entry);
    assert!(!report.onepassword_allowlist.mode_ok);
    assert!(!report.onepassword_allowlist.ready);
    assert!(report.onepassword_allowlist.manual_setup_hint.is_some());

    assert!(
        report
            .installed_clis
            .iter()
            .any(|c| c.name == "rbw" && c.found)
    );
    assert!(
        report
            .installed_clis
            .iter()
            .any(|c| c.name == "op" && !c.found)
    );

    let human = report.format_human();
    assert!(human.contains("read-only check"));
    assert!(human.contains("rbw"));

    // Pure evaluator verifies exact `root:root 0755` + both `omasium` & `omasium-cef` passes.
    let ok_allowlist = evaluate_onepassword_allowlist(
        Path::new("/etc/1password/custom_allowed_browsers"),
        true,
        Some(0),
        Some(0),
        Some(0o755),
        Some("omasium\nomasium-cef\n"),
    );
    assert!(ok_allowlist.ready);
    assert!(ok_allowlist.ownership_ok);
    assert!(ok_allowlist.mode_ok);
    assert!(ok_allowlist.issues.is_empty());
    assert!(ok_allowlist.manual_setup_hint.is_none());

    // Wrong owner fails even with 0755 and both entries.
    let wrong_owner = evaluate_onepassword_allowlist(
        Path::new("/etc/1password/custom_allowed_browsers"),
        true,
        Some(1000),
        Some(1000),
        Some(0o755),
        Some("omasium\nomasium-cef\n"),
    );
    assert!(!wrong_owner.ready);
    assert!(!wrong_owner.ownership_ok);
    assert!(wrong_owner.mode_ok);
}

#[test]
fn passkey_check_inspects_hidraw_bluez_and_static_main_world_extension_conflicts() {
    let tmp = TempDir::new().unwrap();
    let dev_dir = tmp.path().join("dev");
    let sys_hidraw_dir = tmp.path().join("sys/class/hidraw");
    let sys_bt_dir = tmp.path().join("sys/class/bluetooth");
    let proc_dir = tmp.path().join("proc");
    let profiles_dir = tmp.path().join("profiles");
    let dbus_socket = tmp.path().join("system_bus_socket");

    fs::create_dir_all(&dev_dir).unwrap();
    fs::create_dir_all(sys_hidraw_dir.join("hidraw0/device")).unwrap();
    fs::create_dir_all(sys_bt_dir.join("hci0")).unwrap();
    fs::create_dir_all(proc_dir.join("1234")).unwrap();
    fs::create_dir_all(&profiles_dir).unwrap();

    // Synthetic accessible YubiKey hidraw node.
    let hidraw0 = dev_dir.join("hidraw0");
    fs::write(&hidraw0, b"").unwrap();
    fs::set_permissions(&hidraw0, fs::Permissions::from_mode(0o660)).unwrap();
    fs::write(
        sys_hidraw_dir.join("hidraw0/device/uevent"),
        "HID_ID=0003:00001050:00000407\nHID_NAME=Yubico YubiKey FIDO+CCID\n",
    )
    .unwrap();

    // Synthetic BlueZ ready state.
    fs::write(sys_bt_dir.join("hci0/powered"), "true").unwrap();
    fs::write(&dbus_socket, b"").unwrap();
    fs::write(proc_dir.join("1234/comm"), "bluetoothd\n").unwrap();

    // Install 1Password (world: MAIN) in `Main` profile -> single provider, NO conflict.
    let op_dir = profiles_dir.join("Main/extensions/aeblfdkhhhdcdjpifhhbdiojplfjncoa/2.30.0");
    fs::create_dir_all(&op_dir).unwrap();
    fs::write(
        op_dir.join("manifest.json"),
        r#"{
            "manifest_version": 3,
            "name": "1Password – Password Manager",
            "version": "2.30.0",
            "content_scripts": [
                { "matches": ["<all_urls>"], "js": ["webauthn-inject.js"], "world": "MAIN" }
            ]
        }"#,
    )
    .unwrap();

    // Install an unrelated isolated content-script extension in `Main` -> NOT a passkey conflict.
    let other_dir = profiles_dir.join("Main/extensions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/1.0.0");
    fs::create_dir_all(&other_dir).unwrap();
    fs::write(
        other_dir.join("manifest.json"),
        r#"{
            "manifest_version": 3,
            "name": "Markdown Preview Helper",
            "version": "1.0.0",
            "content_scripts": [
                { "matches": ["<all_urls>"], "js": ["content.js"], "world": "ISOLATED" }
            ]
        }"#,
    )
    .unwrap();

    // Install Bitwarden in a SEPARATE profile (`Studio`) -> NO cross-profile conflict!
    let bw_studio =
        profiles_dir.join("Studio/extensions/nngceckbapebfimnlniiiahkandclblb/2026.1.0");
    fs::create_dir_all(&bw_studio).unwrap();
    fs::write(
        bw_studio.join("manifest.json"),
        r#"{
            "manifest_version": 3,
            "name": "Bitwarden Password Manager",
            "version": "2026.1.0",
            "content_scripts": [
                { "matches": ["https://*/*"], "js": ["passkey-main.js"], "world": "MAIN" }
            ]
        }"#,
    )
    .unwrap();

    let paths = PasskeyCheckPaths {
        dev_dir,
        sys_hidraw_dir,
        sys_bluetooth_dir: sys_bt_dir,
        dbus_system_socket: dbus_socket,
        proc_dir,
        profiles_dir: profiles_dir.clone(),
        search_path_dirs: Vec::new(),
    };

    let clean_report = inspect_passkey_environment(&paths);
    assert_eq!(clean_report.readiness, PasskeyReadiness::Ready);
    assert_eq!(clean_report.hidraw.total_count, 1);
    assert_eq!(clean_report.hidraw.accessible_count, 1);
    assert_eq!(clean_report.hidraw.likely_fido_count, 1);
    assert!(clean_report.bluez.ready);
    assert_eq!(clean_report.bluez.adapters, vec!["hci0"]);
    assert_eq!(clean_report.bluez.powered, Some(true));
    let radio = paths.sys_bluetooth_dir.join("hci0/powered");
    fs::write(&radio, "false").unwrap();
    let disabled = inspect_passkey_environment(&paths).bluez;
    assert_eq!(disabled.powered, Some(false));
    assert!(!disabled.ready);
    assert!(disabled.phone_hint().contains("Turn on Bluetooth"));
    fs::create_dir(paths.sys_bluetooth_dir.join("hci0:1")).unwrap();
    fs::create_dir(paths.sys_bluetooth_dir.join("hci1")).unwrap();
    let unknown = inspect_passkey_environment(&paths).bluez;
    assert_eq!(unknown.adapters, vec!["hci0", "hci1"]);
    assert_eq!(unknown.powered, None);
    assert!(!unknown.ready);
    fs::write(paths.sys_bluetooth_dir.join("hci1/powered"), "true").unwrap();
    assert!(inspect_passkey_environment(&paths).bluez.ready);
    assert!(clean_report.extensions.conflicts.is_empty());

    // Now install Bitwarden ALSO in `Main` -> MUST detect dual `"world": "MAIN"` passkey conflict!
    let bw_main = profiles_dir.join("Main/extensions/nngceckbapebfimnlniiiahkandclblb/2026.1.0");
    fs::create_dir_all(&bw_main).unwrap();
    fs::write(
        bw_main.join("manifest.json"),
        r#"{
            "manifest_version": 3,
            "name": "Bitwarden Password Manager",
            "version": "2026.1.0",
            "content_scripts": [
                { "matches": ["https://*/*"], "js": ["passkey-main.js"], "world": "MAIN" }
            ]
        }"#,
    )
    .unwrap();

    let conflict_report = inspect_passkey_environment(&paths);
    assert_eq!(
        conflict_report.readiness,
        PasskeyReadiness::ConflictDetected
    );
    assert_eq!(conflict_report.extensions.conflicts.len(), 1);
    let conflict = &conflict_report.extensions.conflicts[0];
    assert_eq!(conflict.profile, "Main");
    assert_eq!(conflict.conflicting_extensions.len(), 2);
    assert!(conflict.message.contains("MAIN"));

    let human = conflict_report.format_human();
    assert!(human.contains("CONFLICT [Main]"));

    // Disabling one of the two extensions resolves the conflict cleanly.
    fs::write(
        profiles_dir.join("Main/extensions/nngceckbapebfimnlniiiahkandclblb/.disabled"),
        "",
    )
    .unwrap();
    let after_disable = scan_passkey_extension_conflicts(&profiles_dir);
    assert!(after_disable.conflicts.is_empty());
}
