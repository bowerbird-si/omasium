use omasium_broker::{BrokerHost, BrokerServer, OrganizeGrantScope, OwnerScope};
use omasium_core::{BrowserState, FakeClock};
use omasium_engine::FakeEngine;
use omasium_protocol::{
    EXIT_DENIED, EXIT_DISCONNECTED, EXIT_INVALID_REQUEST, EXIT_OK, EXIT_PENDING_DECISION,
    EXIT_STALE_TARGET, EXIT_UNSUPPORTED,
};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn cli_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_omasium-ctl"))
}

fn parse_stdout_json(out: &Output) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&text).unwrap_or_else(|err| {
        panic!(
            "invalid JSON on stdout: {err}\nstdout:\n{text}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn catalog_commands_and_describe_work_offline_without_broker() {
    let out = cli_bin().args(["commands", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(EXIT_OK));
    let json = parse_stdout_json(&out);
    assert_eq!(json["protocol_version"], 1);
    assert!(json["count"].as_u64().unwrap() >= 90);

    let note_cmds = cli_bin()
        .args(["commands", "--domain", "note", "--json"])
        .output()
        .unwrap();
    assert_eq!(note_cmds.status.code(), Some(EXIT_OK));
    let note_json = parse_stdout_json(&note_cmds);
    let actions = note_json["actions"].as_array().unwrap();
    assert!(actions.iter().any(|a| a["id"] == "note.append"));
    assert!(
        actions
            .iter()
            .all(|a| a["forbids_external_clients"] == true)
    );

    let desc = cli_bin()
        .args(["describe", "tab.open", "--json"])
        .output()
        .unwrap();
    assert_eq!(desc.status.code(), Some(EXIT_OK));
    let desc_json = parse_stdout_json(&desc);
    assert_eq!(desc_json["spec"]["id"], "tab.open");

    let unknown = cli_bin()
        .args(["describe", "nonexistent.verb", "--json"])
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(EXIT_UNSUPPORTED));
    let unknown_json = parse_stdout_json(&unknown);
    assert_eq!(unknown_json["exit_code"], EXIT_UNSUPPORTED);
}

#[test]
fn live_broker_unix_socket_ipc_end_to_end_via_compiled_cli() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("broker.sock");
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock);
    let engine = FakeEngine::new();
    let mut host = BrokerHost::new(state, engine);
    let (_pairing_id, owner_token) = host
        .issue_owner_pairing("e2e-cli", OwnerScope::default())
        .unwrap();
    let (_org_id, org_token) = host
        .issue_organize_grant("e2e-org", OrganizeGrantScope::default())
        .unwrap();
    let shared = Arc::new(Mutex::new(host));
    let server = BrokerServer::bind(&sock, Arc::clone(&shared)).unwrap();

    // 1. Paired Owner opens a browser window over the real Unix socket.
    let w_open = cli_bin()
        .args([
            "call",
            "window.open",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(w_open.status.code(), Some(EXIT_OK));
    let w_json = parse_stdout_json(&w_open);
    assert_eq!(w_json["status"], "ok");
    let win_id = w_json["result"]["window_id"].as_str().unwrap().to_owned();

    // 2. Paired Owner opens a tab inside that window via `--window` + `--args`.
    let t_open = cli_bin()
        .args([
            "call",
            "tab.open",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--window",
            &win_id,
            "--args",
            r#"{"url":"https://omasium.dev/phase5"}"#,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(t_open.status.code(), Some(EXIT_OK));
    let t_json = parse_stdout_json(&t_open);
    let tab_id = t_json["result"]["tab_id"].as_str().unwrap().to_owned();

    // 3. Close the tab, then attempt to close it again -> EXIT_STALE_TARGET (13).
    let t_close = cli_bin()
        .args([
            "call",
            "tab.close",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--tab",
            &tab_id,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(t_close.status.code(), Some(EXIT_OK));

    let t_close_stale = cli_bin()
        .args([
            "call",
            "tab.close",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--tab",
            &tab_id,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(t_close_stale.status.code(), Some(EXIT_STALE_TARGET));

    // 4. External client (no token) is strictly denied owner-only `note.read` and `setup.vault`.
    for action in ["note.read", "setup.vault", "window.open"] {
        let denied = cli_bin()
            .args(["call", action, "--socket", sock.to_str().unwrap(), "--json"])
            .output()
            .unwrap();
        assert_eq!(
            denied.status.code(),
            Some(EXIT_DENIED),
            "expected EXIT_DENIED for external client calling {action}"
        );
    }

    // 5. OrganizeGrant (`omag_*`) succeeds on `window.list` and is denied on `note.read`.
    let org_list = cli_bin()
        .args([
            "call",
            "window.list",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            org_token.as_str(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(org_list.status.code(), Some(EXIT_OK));

    let org_note = cli_bin()
        .args([
            "call",
            "note.read",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            org_token.as_str(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(org_note.status.code(), Some(EXIT_DENIED));

    // 6. Forged owner token is rejected with EXIT_DENIED (11).
    let forged = cli_bin()
        .args([
            "call",
            "window.open",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            "omap_forged_invalid_token",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(forged.status.code(), Some(EXIT_DENIED));

    // 7. Disconnected / missing socket exits with EXIT_DISCONNECTED (15).
    let missing_sock = tmp.path().join("no-such.sock");
    let disconn = cli_bin()
        .args([
            "call",
            "commands",
            "--socket",
            missing_sock.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(disconn.status.code(), Some(EXIT_DISCONNECTED));

    server.shutdown();
}

#[test]
fn config_check_show_get_defaults_and_path_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    fs::create_dir_all(&cfg_dir).unwrap();

    let valid_lua = cfg_dir.join("config.lua");
    fs::write(
        &valid_lua,
        r#"
return {
  notes = {
    dir = "~/Notes/custom-omasium",
  },
  vault = {
    backend = "bitwarden",
    clear_clipboard_secs = 20,
  },
}
"#,
    )
    .unwrap();

    // `config path`
    let path_out = cli_bin()
        .args([
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "config",
            "path",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(path_out.status.code(), Some(EXIT_OK));
    let path_json = parse_stdout_json(&path_out);
    assert_eq!(path_json["exists"], true);

    // `config defaults`
    let def_out = cli_bin().args(["config", "defaults"]).output().unwrap();
    assert_eq!(def_out.status.code(), Some(EXIT_OK));
    assert!(String::from_utf8_lossy(&def_out.stdout).contains("return {"));

    // `config check <valid>`
    let check_ok = cli_bin()
        .args(["config", "check", valid_lua.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(check_ok.status.code(), Some(EXIT_OK));
    let check_ok_json = parse_stdout_json(&check_ok);
    assert_eq!(check_ok_json["valid"], true);

    // `config show --json` & `config get vault.clear_clipboard_secs --json`
    let show_out = cli_bin()
        .args([
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "config",
            "show",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(show_out.status.code(), Some(EXIT_OK));
    let show_json = parse_stdout_json(&show_out);
    assert_eq!(
        show_json["config"]["notes"]["dir"],
        "~/Notes/custom-omasium"
    );

    let get_out = cli_bin()
        .args([
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "config",
            "get",
            "vault.clear_clipboard_secs",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(get_out.status.code(), Some(EXIT_OK));
    let get_json = parse_stdout_json(&get_out);
    assert_eq!(get_json["value"], 20);
    assert_eq!(get_json["managed_by_lua"], true);

    // Invalid Lua config fails `config check` with EXIT_INVALID_REQUEST (2).
    let bad_lua = tmp.path().join("bad.lua");
    fs::write(
        &bad_lua,
        r#"
return {
  vault = {
    backend = "not_a_real_vault",
  },
}
"#,
    )
    .unwrap();
    let check_bad = cli_bin()
        .args(["config", "check", bad_lua.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(check_bad.status.code(), Some(EXIT_INVALID_REQUEST));
    let check_bad_json = parse_stdout_json(&check_bad);
    assert_eq!(check_bad_json["valid"], false);
    assert!(!check_bad_json["diagnostics"].as_array().unwrap().is_empty());
}

#[test]
fn extract_subcommand_converts_html_to_canonical_markdown_and_json() {
    let tmp = TempDir::new().unwrap();
    let html_path = tmp.path().join("article.html");
    fs::write(
        &html_path,
        r#"<!doctype html>
<html>
  <head><title>Omasium Phase 5</title></head>
  <body>
    <nav><a href="/home">Nav noise</a></nav>
    <article>
      <h1>Omasium Phase 5</h1>
      <p>Read the <a href="/docs/notes?utm_source=test&section=3">notes spec</a> for details.</p>
    </article>
  </body>
</html>
"#,
    )
    .unwrap();

    let md_out = cli_bin()
        .args([
            "extract",
            html_path.to_str().unwrap(),
            "--mode",
            "article",
            "--base-url",
            "https://omasium.dev/blog/p5",
        ])
        .output()
        .unwrap();
    assert_eq!(md_out.status.code(), Some(EXIT_OK));
    let md = String::from_utf8_lossy(&md_out.stdout);
    assert!(md.contains("Omasium Phase 5"));
    assert!(md.contains("https://omasium.dev/docs/notes?section=3"));
    assert!(!md.contains("utm_source"));

    let json_out = cli_bin()
        .args([
            "extract",
            html_path.to_str().unwrap(),
            "--mode",
            "full",
            "--base-url",
            "https://omasium.dev/blog/p5",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(EXIT_OK));
    let json = parse_stdout_json(&json_out);
    assert_eq!(json["report"]["mode"], "full");
    assert!(
        json["markdown"]
            .as_str()
            .unwrap()
            .contains("Omasium Phase 5")
    );
}

#[test]
fn note_path_append_read_list_and_private_consent_guard_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let notes_dir = tmp.path().join("notes");

    // 1. Append plain text to a workspace note (`ws-shell.md`).
    let ws_append = cli_bin()
        .args([
            "note",
            "append",
            "--dir",
            notes_dir.to_str().unwrap(),
            "--workspace",
            "shell",
            "--text",
            "- check EDID serial fallback",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(ws_append.status.code(), Some(EXIT_OK));
    let ws_json = parse_stdout_json(&ws_append);
    assert!(ws_json["path"].as_str().unwrap().ends_with("ws-shell.md"));

    // 2. Append blockquote selection to a Page URL note (with UTM/fragment noise).
    let page_append = cli_bin()
        .args([
            "note",
            "append",
            "--dir",
            notes_dir.to_str().unwrap(),
            "--url",
            "https://github.com/omarchy/shell/pull/482?utm_source=cli#top",
            "--quote",
            "Zero vertical page jump when folding rail.",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(page_append.status.code(), Some(EXIT_OK));

    // 3. `note path` and `note read` using cleaned equivalent URL without UTM/fragment.
    let path_out = cli_bin()
        .args([
            "note",
            "path",
            "--dir",
            notes_dir.to_str().unwrap(),
            "--url",
            "https://github.com/omarchy/shell/pull/482",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(path_out.status.code(), Some(EXIT_OK));
    let path_json = parse_stdout_json(&path_out);
    assert_eq!(path_json["has_note"], true);

    let read_out = cli_bin()
        .args([
            "note",
            "read",
            "--dir",
            notes_dir.to_str().unwrap(),
            "--url",
            "https://github.com/omarchy/shell/pull/482",
        ])
        .output()
        .unwrap();
    assert_eq!(read_out.status.code(), Some(EXIT_OK));
    let body = String::from_utf8_lossy(&read_out.stdout);
    assert!(body.contains("> Zero vertical page jump when folding rail."));
    assert!(body.contains("https://github.com/omarchy/shell/pull/482"));
    assert!(!body.contains("utm_source"));

    // 4. Private window write WITHOUT `--confirm-private-write` is refused (`EXIT_PENDING_DECISION`).
    let priv_refused = cli_bin()
        .args([
            "note",
            "append",
            "--dir",
            notes_dir.to_str().unwrap(),
            "--url",
            "https://private.example/secret",
            "--text",
            "do not persist silently",
            "--private",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(priv_refused.status.code(), Some(EXIT_PENDING_DECISION));

    // Confirming with `--confirm-private-write` succeeds cleanly.
    let priv_ok = cli_bin()
        .args([
            "note",
            "append",
            "--dir",
            notes_dir.to_str().unwrap(),
            "--url",
            "https://private.example/secret",
            "--text",
            "explicitly confirmed",
            "--private",
            "--confirm-private-write",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(priv_ok.status.code(), Some(EXIT_OK));

    // 5. `note list --json` lists all 3 saved notes.
    let list_out = cli_bin()
        .args([
            "note",
            "list",
            "--dir",
            notes_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(list_out.status.code(), Some(EXIT_OK));
    let list_json = parse_stdout_json(&list_out);
    assert_eq!(list_json["notes"].as_array().unwrap().len(), 3);
}

#[test]
fn setup_vault_and_auth_passkey_check_json_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let omasium_hosts = tmp.path().join("omasium-hosts");
    let chromium_hosts = tmp.path().join("chromium-hosts");
    let allowlist = tmp.path().join("custom_allowed_browsers");
    fs::create_dir_all(&omasium_hosts).unwrap();
    fs::create_dir_all(&chromium_hosts).unwrap();
    fs::write(&allowlist, "omasium\nomasium-cef\n").unwrap();
    fs::set_permissions(&allowlist, fs::Permissions::from_mode(0o755)).unwrap();

    let setup_out = cli_bin()
        .args([
            "setup",
            "vault",
            "--omasium-hosts-dir",
            omasium_hosts.to_str().unwrap(),
            "--system-hosts-dir",
            tmp.path().join("none").to_str().unwrap(),
            "--chromium-hosts-dir",
            chromium_hosts.to_str().unwrap(),
            "--onepassword-allowlist",
            allowlist.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(setup_out.status.code(), Some(EXIT_OK));
    let setup_json = parse_stdout_json(&setup_out);
    assert_eq!(setup_json["read_only"], true);
    assert_eq!(setup_json["onepassword_allowlist"]["exists"], true);
    assert_eq!(
        setup_json["onepassword_allowlist"]["has_omasium_entry"],
        true
    );
    assert_eq!(
        setup_json["onepassword_allowlist"]["has_omasium_cef_entry"],
        true
    );
    assert_eq!(setup_json["onepassword_allowlist"]["mode_ok"], true);

    // Passkey check detecting dual MV3 "world": "MAIN" passkey extension conflict.
    let profiles_dir = tmp.path().join("profiles");
    let ext1 = profiles_dir.join("Main/extensions/aeblfdkhhhdcdjpifhhbdiojplfjncoa/2.30.0");
    let ext2 = profiles_dir.join("Main/extensions/nngceckbapebfimnlniiiahkandclblb/2026.1.0");
    fs::create_dir_all(&ext1).unwrap();
    fs::create_dir_all(&ext2).unwrap();
    fs::write(
        ext1.join("manifest.json"),
        r#"{"manifest_version":3,"name":"1Password","version":"2.30.0","content_scripts":[{"matches":["<all_urls>"],"js":["webauthn.js"],"world":"MAIN"}]}"#,
    )
    .unwrap();
    fs::write(
        ext2.join("manifest.json"),
        r#"{"manifest_version":3,"name":"Bitwarden","version":"2026.1.0","content_scripts":[{"matches":["https://*/*"],"js":["passkey.js"],"world":"MAIN"}]}"#,
    )
    .unwrap();

    let pk_out = cli_bin()
        .args([
            "auth",
            "passkey-check",
            "--profiles-dir",
            profiles_dir.to_str().unwrap(),
            "--dev-dir",
            tmp.path().join("empty-dev").to_str().unwrap(),
            "--sys-hidraw-dir",
            tmp.path().join("empty-sys-hid").to_str().unwrap(),
            "--sys-bluetooth-dir",
            tmp.path().join("empty-bt").to_str().unwrap(),
            "--dbus-socket",
            tmp.path().join("missing-dbus").to_str().unwrap(),
            "--proc-dir",
            tmp.path().join("empty-proc").to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(pk_out.status.code(), Some(EXIT_OK));
    let pk_json = parse_stdout_json(&pk_out);
    assert_eq!(pk_json["readiness"], "conflict_detected");
    assert_eq!(
        pk_json["extensions"]["conflicts"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn page_and_workflow_automation_actions_contract_parity_via_cli() {
    use omasium_protocol::{ActionCatalog, AuthorityRequirement};

    let catalog = ActionCatalog::standard();
    let automation_specs: Vec<_> = catalog
        .list()
        .into_iter()
        .filter(|spec| spec.id.as_str().starts_with("page.") || spec.id.as_str() == "workflow.run")
        .collect();

    let expected_shipped = [
        "page.origin",
        "page.snapshot",
        "page.read_text",
        "page.select_option",
        "page.canvas_view",
        "page.choose_file",
        "page.click",
        "page.fill",
        "page.press",
        "page.wait",
        "page.eval",
        "page.extract_markdown",
        "workflow.run",
    ];
    for id in expected_shipped {
        assert!(
            automation_specs.iter().any(|s| s.id.as_str() == id),
            "expected '{id}' in ActionCatalog"
        );
    }

    // 1. Offline `commands --json` exposes every `page.*` and `workflow.run` action.
    let cmds_out = cli_bin().args(["commands", "--json"]).output().unwrap();
    assert_eq!(cmds_out.status.code(), Some(EXIT_OK));
    let cmds_json = parse_stdout_json(&cmds_out);
    let listed_ids: std::collections::BTreeSet<&str> = cmds_json["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    for spec in &automation_specs {
        assert!(
            listed_ids.contains(spec.id.as_str()),
            "CLI `commands --json` missing action '{}'",
            spec.id
        );
    }

    // 2. Offline `describe <action> --json` matches every catalog param & authority.
    for spec in &automation_specs {
        let desc_out = cli_bin()
            .args(["describe", spec.id.as_str(), "--json"])
            .output()
            .unwrap();
        assert_eq!(
            desc_out.status.code(),
            Some(EXIT_OK),
            "describe failed for '{}'",
            spec.id
        );
        let desc_json = parse_stdout_json(&desc_out);
        assert_eq!(desc_json["spec"]["id"], spec.id.as_str());
        let described_params: Vec<&str> = desc_json["spec"]["params"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        let expected_params: Vec<&str> = spec.params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            described_params, expected_params,
            "CLI describe param mismatch for '{}'",
            spec.id
        );
    }

    // 3. Live Unix-socket invocation & authority contract parity across all automation actions.
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("broker.sock");
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock);
    let engine = FakeEngine::new();
    let mut host = BrokerHost::new(state, engine);
    let (_pairing_id, owner_token) = host
        .issue_owner_pairing("cli-parity-owner", OwnerScope::default())
        .unwrap();
    let shared = Arc::new(Mutex::new(host));
    let server = BrokerServer::bind(&sock, Arc::clone(&shared)).unwrap();

    let w_open = cli_bin()
        .args([
            "call",
            "window.open",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(w_open.status.code(), Some(EXIT_OK));
    let win_id = parse_stdout_json(&w_open)["result"]["window_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let t_open = cli_bin()
        .args([
            "call",
            "tab.open",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--window",
            &win_id,
            "--args",
            r#"{"url":"https://omasium.dev/automation"}"#,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(t_open.status.code(), Some(EXIT_OK));
    let tab_id = parse_stdout_json(&t_open)["result"]["tab_id"]
        .as_str()
        .unwrap()
        .to_owned();

    for spec in &automation_specs {
        let sample_args = match spec.id.as_str() {
            "page.origin" => r#"{}"#,
            "page.read_text" => r#"{"scope":"dialog","offset":0,"max_chars":4000}"#,
            "page.select_option" => {
                r#"{"role":"combobox","name":"Storage","label":"2 x 960 GB NVMe","timeout_ms":3000}"#
            }
            "page.canvas_view" => r#"{"selector":"canvas","max_width":800,"max_height":600}"#,
            "page.choose_file" => r#"{"selector":"input[type=file]","reason":"Attach mock ISO"}"#,
            "page.click" => r#"{"role":"button","name":"Submit","timeout_ms":3000}"#,
            "page.fill" => {
                r#"{"role":"textbox","name":"Search","value":"omasium","timeout_ms":3000}"#
            }
            "page.press" => r#"{"key":"Enter"}"#,
            "page.wait" => r##"{"selector":"#ready","timeout_ms":2000}"##,
            "page.eval" => r#"{"expression":"1 + 1"}"#,
            "page.extract_markdown" => r#"{"mode":"article"}"#,
            "workflow.run" => r#"{"script":"return 42","timeout_ms":4000}"#,
            _ => "{}",
        };

        // Owner call parses cleanly, authenticates, passes catalog validation, and reaches dispatch.
        let owner_call = cli_bin()
            .args([
                "call",
                spec.id.as_str(),
                "--socket",
                sock.to_str().unwrap(),
                "--token",
                owner_token.as_str(),
                "--tab",
                &tab_id,
                "--args",
                sample_args,
                "--json",
            ])
            .output()
            .unwrap();
        let owner_code = owner_call.status.code();
        assert!(
            owner_code == Some(EXIT_OK) || owner_code == Some(EXIT_UNSUPPORTED),
            "owner call for '{}' unexpectedly failed with {:?}: {}",
            spec.id,
            owner_code,
            String::from_utf8_lossy(&owner_call.stdout)
        );
        let owner_json = parse_stdout_json(&owner_call);
        assert_eq!(owner_json["action"], spec.id.as_str());

        // Unprivileged external caller without approval is strictly denied.
        let ext_denied = cli_bin()
            .args([
                "call",
                spec.id.as_str(),
                "--socket",
                sock.to_str().unwrap(),
                "--tab",
                &tab_id,
                "--args",
                sample_args,
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            ext_denied.status.code(),
            Some(EXIT_DENIED),
            "external call without approval for '{}' must be denied",
            spec.id
        );

        // External caller WITH `--request-approval`: OwnerOnly stays denied; OwnerOrApprovedGrant queues PendingDecision.
        let ext_req_approval = cli_bin()
            .args([
                "call",
                spec.id.as_str(),
                "--socket",
                sock.to_str().unwrap(),
                "--tab",
                &tab_id,
                "--args",
                sample_args,
                "--request-approval",
                "--json",
            ])
            .output()
            .unwrap();
        let expected_ext_code = if spec.authority == AuthorityRequirement::OwnerOnly {
            EXIT_DENIED
        } else {
            EXIT_PENDING_DECISION
        };
        assert_eq!(
            ext_req_approval.status.code(),
            Some(expected_ext_code),
            "external --request-approval mismatch for '{}'",
            spec.id
        );
    }

    // 4. `omasium-ctl run --list` and `omasium-ctl run <file.lua>` wire cleanly to `workflow.run`.
    let cfg_dir = tmp.path().join("cfg");
    let wf_dir = cfg_dir.join("workflows");
    fs::create_dir_all(&wf_dir).unwrap();
    let wf_file = wf_dir.join("smoke.lua");
    fs::write(&wf_file, "-- Smoke workflow\nreturn { ok = true }\n").unwrap();

    let list_out = cli_bin()
        .args([
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "run",
            "--list",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(list_out.status.code(), Some(EXIT_OK));
    let list_json = parse_stdout_json(&list_out);
    assert!(
        list_json
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "smoke")
    );

    let run_out = cli_bin()
        .args([
            "--config-dir",
            cfg_dir.to_str().unwrap(),
            "run",
            wf_file.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--tab",
            &tab_id,
            "--json",
        ])
        .output()
        .unwrap();
    let run_code = run_out.status.code();
    assert!(run_code == Some(EXIT_OK) || run_code == Some(EXIT_UNSUPPORTED));
    let run_json = parse_stdout_json(&run_out);
    assert_eq!(run_json["action"], "workflow.run");

    server.shutdown();
}

#[test]
fn shell_ui_tree_is_owner_only_and_returns_structured_chrome_snapshot() {
    let desc = cli_bin()
        .args(["describe", "shell.ui_tree", "--json"])
        .output()
        .unwrap();
    assert_eq!(desc.status.code(), Some(EXIT_OK));
    let desc_json = parse_stdout_json(&desc);
    assert_eq!(desc_json["spec"]["id"], "shell.ui_tree");
    assert_eq!(desc_json["spec"]["authority"], "owner_only");
    assert_eq!(desc_json["spec"]["forbids_external_clients"], true);

    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("broker.sock");
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock);
    let engine = FakeEngine::new();
    let mut host = BrokerHost::new(state, engine);
    let (_pairing_id, owner_token) = host
        .issue_owner_pairing("chrome-tree-owner", OwnerScope::default())
        .unwrap();
    let (_org_id, org_token) = host
        .issue_organize_grant("chrome-tree-org", OrganizeGrantScope::default())
        .unwrap();
    let shared = Arc::new(Mutex::new(host));
    let server = BrokerServer::bind(&sock, Arc::clone(&shared)).unwrap();

    // Open a window and tab first as owner.
    let w_open = cli_bin()
        .args([
            "call",
            "window.open",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(w_open.status.code(), Some(EXIT_OK));
    let win_id = parse_stdout_json(&w_open)["result"]["window_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let t_open = cli_bin()
        .args([
            "call",
            "tab.open",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--window",
            &win_id,
            "--args",
            r#"{"url":"https://omasium.dev/inspect"}"#,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(t_open.status.code(), Some(EXIT_OK));

    // Owner call to `shell.ui_tree` succeeds with deterministic chrome snapshot.
    let owner_tree = cli_bin()
        .args([
            "call",
            "shell.ui_tree",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            owner_token.as_str(),
            "--window",
            &win_id,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(owner_tree.status.code(), Some(EXIT_OK));
    let tree_json = parse_stdout_json(&owner_tree);
    assert_eq!(tree_json["status"], "ok");
    assert_eq!(tree_json["result"]["schema_version"], 1);
    assert_eq!(tree_json["result"]["window"]["window_id"], win_id);
    assert_eq!(tree_json["result"]["root"]["id"], "window-root");
    assert_eq!(tree_json["result"]["tabs"].as_array().unwrap().len(), 1);

    // External caller & OrganizeGrant caller are strictly denied `shell.ui_tree`.
    let ext_denied = cli_bin()
        .args([
            "call",
            "shell.ui_tree",
            "--socket",
            sock.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(ext_denied.status.code(), Some(EXIT_DENIED));

    let org_denied = cli_bin()
        .args([
            "call",
            "shell.ui_tree",
            "--socket",
            sock.to_str().unwrap(),
            "--token",
            org_token.as_str(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(org_denied.status.code(), Some(EXIT_DENIED));

    server.shutdown();
}
