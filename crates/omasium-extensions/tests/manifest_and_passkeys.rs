use omasium_extensions::{
    ContentScriptWorld, IconSpec, KnownPasswordManager, PasskeyCandidate, analyze_capabilities,
    detect_passkey_conflicts, load_manifest_from_dir, parse_manifest_str,
};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

#[test]
fn parses_full_mv3_manifest_and_resolves_default_locale_messages() {
    let dir = tempdir().unwrap();
    let locale_dir = dir.path().join("_locales").join("en_US");
    fs::create_dir_all(&locale_dir).unwrap();

    // Include UTF-8 BOM to verify BOM stripping on real-world extension bundles.
    fs::write(
        locale_dir.join("messages.json"),
        "\u{feff}{\n\
            \"extName\": { \"message\": \"1Password – Password Manager\" },\n\
            \"extDesc\": { \"message\": \"Autofill logins and passkeys securely.\" },\n\
            \"actionTitle\": { \"message\": \"Open 1Password\" },\n\
            \"cmdAutofill\": { \"message\": \"Autofill current login form\" }\n\
        }",
    )
    .unwrap();

    fs::write(
        dir.path().join("manifest.json"),
        r#"{
            "manifest_version": 3,
            "name": "__MSG_EXTNAME__",
            "version": "8.10.42.1",
            "description": "__MSG_extDesc__ (__MSG_unresolved_token__)",
            "default_locale": "en-US",
            "action": {
                "default_popup": "popup/index.html",
                "default_title": "__MSG_actionTitle__",
                "default_icon": {
                    "16": "icons/16.png",
                    "32": "icons/32.png",
                    "48": "icons/48.png"
                }
            },
            "icons": {
                "128": "icons/128.png"
            },
            "permissions": ["storage", "nativeMessaging", "tabs"],
            "optional_permissions": ["clipboardWrite"],
            "host_permissions": ["https://*/*"],
            "commands": {
                "autofill": {
                    "suggested_key": {
                        "default": "Ctrl+Shift+X",
                        "linux": "Ctrl+Shift+L"
                    },
                    "description": "__MSG_cmdAutofill__"
                }
            },
            "content_scripts": [
                {
                    "matches": ["https://*/*"],
                    "js": ["scripts/webauthn_main.js"],
                    "run_at": "document_start",
                    "world": "MAIN"
                },
                {
                    "matches": ["https://*/*"],
                    "js": ["scripts/isolated.js"],
                    "world": "ISOLATED"
                }
            ],
            "web_accessible_resources": [
                {
                    "resources": ["inline/menu.html"],
                    "matches": ["https://*/*"],
                    "use_dynamic_url": true
                }
            ],
            "externally_connectable": {
                "matches": ["https://1password.com/*"],
                "accepts_tls_channel_id": false
            }
        }"#,
    )
    .unwrap();

    let manifest = load_manifest_from_dir(dir.path()).expect("load MV3 manifest");
    assert!(manifest.is_mv3());
    assert_eq!(manifest.name, "1Password – Password Manager");
    assert_eq!(
        manifest.description.as_deref(),
        Some("Autofill logins and passkeys securely. (__MSG_unresolved_token__)")
    );
    assert_eq!(manifest.effective_popup(), Some("popup/index.html"));
    assert_eq!(manifest.effective_action_title(), "Open 1Password");
    assert_eq!(manifest.effective_icon(24), Some("icons/32.png"));
    assert_eq!(manifest.effective_icon(64), Some("icons/48.png"));
    assert_eq!(
        manifest.commands["autofill"].suggested_key.for_linux(),
        Some("Ctrl+Shift+L")
    );
    assert_eq!(
        manifest.commands["autofill"].description.as_deref(),
        Some("Autofill current login form")
    );
    assert_eq!(manifest.content_scripts.len(), 2);
    assert_eq!(manifest.content_scripts[0].world, ContentScriptWorld::Main);
    assert_eq!(
        manifest.content_scripts[1].world,
        ContentScriptWorld::Isolated
    );
    assert_eq!(manifest.web_accessible_resources.len(), 1);
    assert!(manifest.web_accessible_resources[0].use_dynamic_url);
    assert_eq!(
        manifest.externally_connectable.as_ref().unwrap().matches,
        vec!["https://1password.com/*"]
    );

    let caps = analyze_capabilities(
        "aeblfdkhhhdcdjpifhhbdiojplfjncoa",
        &manifest,
        Some(dir.path()),
    );
    assert_eq!(
        caps.known_password_manager,
        Some(KnownPasswordManager::OnePassword)
    );
    assert!(caps.uses_native_messaging);
    assert!(caps.has_action_popup);
    assert!(caps.has_all_urls_host_access);
    assert!(caps.has_main_world_content_scripts);
    assert!(caps.passkey_capable);
}

#[test]
fn parses_mv2_browser_action_and_string_web_accessible_resources() {
    let manifest = parse_manifest_str(
        r#"{
            "manifest_version": 2,
            "name": "Legacy Tool",
            "version": "2.0",
            "browser_action": {
                "default_popup": "legacy_popup.html",
                "default_icon": "single_icon.png"
            },
            "permissions": ["tabs", "https://example.com/*"],
            "web_accessible_resources": ["inject.js", "icon.svg"]
        }"#,
    )
    .expect("parse MV2 manifest");

    assert!(!manifest.is_mv3());
    assert_eq!(manifest.effective_popup(), Some("legacy_popup.html"));
    assert_eq!(
        manifest.browser_action.as_ref().unwrap().default_icon,
        IconSpec::Single("single_icon.png".to_owned())
    );
    assert_eq!(manifest.effective_icon(16), Some("single_icon.png"));
    assert_eq!(manifest.api_permissions(), vec!["tabs"]);
    assert_eq!(
        manifest.effective_host_permissions(),
        vec!["https://example.com/*"]
    );
    assert_eq!(
        manifest.web_accessible_resources[0].resources,
        vec!["inject.js", "icon.svg"]
    );
}

#[test]
fn classifies_known_password_managers_and_detects_dual_passkey_conflicts() {
    assert_eq!(
        KnownPasswordManager::from_extension_id("aeblfdkhhhdcdjpifhhbdiojplfjncoa"),
        Some(KnownPasswordManager::OnePassword)
    );
    assert_eq!(
        KnownPasswordManager::from_extension_id("nngceckbapebfimnlniiiahkandclblb"),
        Some(KnownPasswordManager::Bitwarden)
    );
    assert_eq!(
        KnownPasswordManager::from_extension_id("ghmbeldphafepmbegfdlkpapadhbakde"),
        Some(KnownPasswordManager::ProtonPass)
    );
    assert_eq!(
        KnownPasswordManager::from_extension_id("oboonakemofpalcgghocfoadofidjkkk"),
        Some(KnownPasswordManager::KeePassXcBrowser)
    );

    let op_manifest = parse_manifest_str(
        r#"{
            "manifest_version": 3,
            "name": "1Password",
            "version": "8.10.0",
            "content_scripts": [{"matches": ["<all_urls>"], "js": ["main.js"], "world": "MAIN"}]
        }"#,
    )
    .unwrap();
    let bw_manifest = parse_manifest_str(
        r#"{
            "manifest_version": 3,
            "name": "Bitwarden",
            "version": "2026.1.0",
            "content_scripts": [{"matches": ["<all_urls>"], "js": ["passkey.js"], "world": "MAIN"}]
        }"#,
    )
    .unwrap();
    let benign_manifest = parse_manifest_str(
        r#"{
            "manifest_version": 3,
            "name": "JSON Formatter",
            "version": "1.0.0",
            "content_scripts": [{"matches": ["<all_urls>"], "js": ["format.js"]}]
        }"#,
    )
    .unwrap();

    let op_caps = analyze_capabilities("aeblfdkhhhdcdjpifhhbdiojplfjncoa", &op_manifest, None);
    let bw_caps = analyze_capabilities("nngceckbapebfimnlniiiahkandclblb", &bw_manifest, None);
    let benign_caps =
        analyze_capabilities("bcjindcccaagfpapjjmafapmmgkkhgoa", &benign_manifest, None);

    assert!(op_caps.passkey_capable);
    assert!(bw_caps.passkey_capable);
    assert!(!benign_caps.passkey_capable);

    // 1 enabled passkey manager + 1 benign extension -> no conflict.
    let single = detect_passkey_conflicts(
        "Main",
        [
            PasskeyCandidate {
                extension_id: "aeblfdkhhhdcdjpifhhbdiojplfjncoa",
                name: "1Password",
                enabled: true,
                capabilities: &op_caps,
            },
            PasskeyCandidate {
                extension_id: "bcjindcccaagfpapjjmafapmmgkkhgoa",
                name: "JSON Formatter",
                enabled: true,
                capabilities: &benign_caps,
            },
        ],
    );
    assert!(single.is_none());

    // 2 enabled passkey managers -> conflict detected in Chromium lexicographical ID order
    // (Bitwarden `nngc...` > 1Password `aebl...`, so Bitwarden deterministically shadows 1Password).
    let dual = detect_passkey_conflicts(
        "Main",
        [
            PasskeyCandidate {
                extension_id: "nngceckbapebfimnlniiiahkandclblb",
                name: "Bitwarden",
                enabled: true,
                capabilities: &bw_caps,
            },
            PasskeyCandidate {
                extension_id: "aeblfdkhhhdcdjpifhhbdiojplfjncoa",
                name: "1Password",
                enabled: true,
                capabilities: &op_caps,
            },
        ],
    )
    .expect("dual passkey conflict should be detected");

    assert_eq!(dual.profile, "Main");
    assert_eq!(
        dual.winning_extension_id,
        "nngceckbapebfimnlniiiahkandclblb"
    );
    assert_eq!(
        dual.shadowed_extension_ids,
        vec!["aeblfdkhhhdcdjpifhhbdiojplfjncoa"]
    );
    assert!(dual.warning_message.contains("Bitwarden"));
    assert!(dual.warning_message.contains("1Password"));

    // Disabling one provider resolves the conflict immediately.
    let resolved = detect_passkey_conflicts(
        "Main",
        [
            PasskeyCandidate {
                extension_id: "nngceckbapebfimnlniiiahkandclblb",
                name: "Bitwarden",
                enabled: false,
                capabilities: &bw_caps,
            },
            PasskeyCandidate {
                extension_id: "aeblfdkhhhdcdjpifhhbdiojplfjncoa",
                name: "1Password",
                enabled: true,
                capabilities: &op_caps,
            },
        ],
    );
    assert!(resolved.is_none());
}

#[test]
fn detects_passkey_conflict_on_phase3_auth_probe_fixtures() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let vault_dir = workspace_root.join("fixtures/auth-probe/ext-vault-sim");
    let conflict_dir = workspace_root.join("fixtures/auth-probe/ext-passkey-conflict");

    let vault_manifest = load_manifest_from_dir(&vault_dir).expect("load ext-vault-sim");
    let conflict_manifest =
        load_manifest_from_dir(&conflict_dir).expect("load ext-passkey-conflict");

    let vault_caps = analyze_capabilities(
        "elgpfapolkelpdjbclojcmcphefljcek",
        &vault_manifest,
        Some(&vault_dir),
    );
    let conflict_caps = analyze_capabilities(
        "gkoleaiakiefjffijmigmpabmbfoheof",
        &conflict_manifest,
        Some(&conflict_dir),
    );

    assert!(vault_caps.intercepts_webauthn_credentials);
    assert!(vault_caps.passkey_capable);
    assert!(conflict_caps.intercepts_webauthn_credentials);
    assert!(conflict_caps.passkey_capable);

    let report = detect_passkey_conflicts(
        "Main",
        [
            PasskeyCandidate {
                extension_id: "elgpfapolkelpdjbclojcmcphefljcek",
                name: &vault_manifest.name,
                enabled: true,
                capabilities: &vault_caps,
            },
            PasskeyCandidate {
                extension_id: "gkoleaiakiefjffijmigmpabmbfoheof",
                name: &conflict_manifest.name,
                enabled: true,
                capabilities: &conflict_caps,
            },
        ],
    )
    .expect("phase 3 dual-extension fixture conflict");

    // Matches docs/phase-3-auth-extensions.md §3.2(5): gkole... always shadows elgpf...
    assert_eq!(
        report.winning_extension_id,
        "gkoleaiakiefjffijmigmpabmbfoheof"
    );
    assert_eq!(
        report.shadowed_extension_ids,
        vec!["elgpfapolkelpdjbclojcmcphefljcek"]
    );
}
