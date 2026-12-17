use omasium_broker::CallerIdentity;
use omasium_config::NotesConfig;
use omasium_core::{PinId, UlidGenerator};
use omasium_notes::{
    NoteAccessContext, NoteKey, NoteScope, NoteSummaryScope, NotesError, NotesStore,
    canonicalize_note_url, format_selection_quote, require_explicit_private_consent,
    require_owner_only, slugify_workspace,
};
use omasium_protocol::ActionStatus;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

#[test]
fn canonical_url_cleaning_strips_tracking_fragments_and_noise() {
    let a = canonicalize_note_url(
        "HTTPS://GitHub.com/omarchy/shell/pull/482/?utm_source=slack&b=2&fbclid=xyz&a=1#discussion_r123",
    )
    .unwrap();
    let b = canonicalize_note_url(
        "https://github.com/omarchy/shell/pull/482?a=1&b=2&gclid=999&mc_cid=abc&ref=nav#/files",
    )
    .unwrap();
    assert_eq!(a, "https://github.com/omarchy/shell/pull/482?a=1&b=2");
    assert_eq!(a, b);

    // Embedded credentials and default ports are stripped so they never leak into keys.
    let creds =
        canonicalize_note_url("https://alice:secret@docs.example.com:443/guide/?utm_medium=email")
            .unwrap();
    assert_eq!(creds, "https://docs.example.com/guide");

    // Trailing dot FQDN normalizes cleanly.
    let fqdn = canonicalize_note_url("https://example.com./article/").unwrap();
    assert_eq!(fqdn, "https://example.com/article");

    // Non-root trailing slash is removed; root path stays canonical.
    let root = canonicalize_note_url("https://example.com/").unwrap();
    assert_eq!(root, "https://example.com/");

    // Dangerous schemes and non-http(s) URLs are rejected.
    for bad in [
        "javascript:alert(1)",
        "  java\tscript:alert(1)",
        "data:text/html,<h1>x</h1>",
        "file:///etc/passwd",
        "blob:https://example.com/abc",
        "ftp://example.com/file",
    ] {
        assert!(
            matches!(
                canonicalize_note_url(bad),
                Err(NotesError::BlockedUrlScheme { .. })
            ),
            "expected BlockedUrlScheme for '{bad}'"
        );
    }
    assert!(matches!(
        canonicalize_note_url(""),
        Err(NotesError::InvalidUrl { .. })
    ));
}

#[test]
fn page_url_pin_and_workspace_keys_are_deterministic_and_safe() {
    let k1 = NoteKey::for_page_url("https://github.com/omarchy/shell/pull/482?utm_source=x#top")
        .unwrap();
    let k2 = NoteKey::for_page_url("https://github.com/omarchy/shell/pull/482/#bottom").unwrap();
    assert_eq!(k1, k2);
    assert_eq!(k1.scope(), NoteScope::Page);
    assert_eq!(k1.file_name(), k2.file_name());
    assert!(k1.file_name().starts_with("page-github-com-"));
    assert!(k1.file_name().ends_with(".md"));

    // Pin binding overrides drifted URL so the pin keeps its note attached.
    let mut ulids = UlidGenerator::with_seed(42);
    let pin_id = PinId::from_ulid(ulids.generate(1_700_000_000_000));
    let pin_a = NoteKey::for_page_or_pin("https://github.com/omarchy/shell", Some(pin_id)).unwrap();
    let pin_b =
        NoteKey::for_page_or_pin("https://github.com/omarchy/shell/issues/99", Some(pin_id))
            .unwrap();
    assert_eq!(pin_a, pin_b);
    assert_eq!(pin_a.scope(), NoteScope::Page);
    assert_eq!(pin_a.file_name(), format!("pin-{}.md", pin_id.as_ulid()));

    // Workspace scratchpad maps to `ws-<slug>.md`.
    let ws = NoteKey::for_workspace("Shell").unwrap();
    assert_eq!(ws.scope(), NoteScope::Workspace);
    assert_eq!(ws.file_name(), "ws-shell.md");

    let ws2 = NoteKey::for_workspace("Omarchy Shell_2").unwrap();
    assert_eq!(ws2.file_name(), "ws-omarchy-shell-2.md");

    // Path traversal slugs are rejected outright.
    for bad_slug in ["", "   ", "../etc/passwd", "a/b", "a\\b", "..", "foo\0bar"] {
        assert!(
            matches!(
                slugify_workspace(bad_slug),
                Err(NotesError::InvalidWorkspaceSlug { .. })
            ),
            "expected InvalidWorkspaceSlug for '{bad_slug:?}'"
        );
    }
}

#[test]
fn read_write_append_selection_has_note_list_and_delete_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let notes_dir = tmp.path().join("notes");
    let cfg = NotesConfig {
        dir: notes_dir.to_string_lossy().into_owned(),
    };
    let store = NotesStore::from_config(&cfg);
    let owner = NoteAccessContext::local_owner();

    let page_key =
        NoteKey::for_page_url("https://docs.rs/gpui/latest/gpui/?utm_campaign=release#structs")
            .unwrap();
    let ws_key = NoteKey::for_workspace("shell").unwrap();
    let mut ulids = UlidGenerator::with_seed(99);
    let pin_id = PinId::from_ulid(ulids.generate(1_700_000_000_001));
    let pin_key = NoteKey::for_pin(pin_id);

    // Before writing, `has_note` is false (`•` dot off) and `read_note` is None.
    assert!(!store.has_note(&page_key));
    assert_eq!(store.read_note(&owner, &page_key).unwrap(), None);

    // Write initial note and verify 0600 permissions + `has_note` true.
    let doc = store
        .write_note(&owner, &page_key, "# GPUI notes\n\nCheck Wayland scale.\n")
        .unwrap();
    assert!(store.has_note(&page_key));
    assert_eq!(doc.content_sha256.len(), 64);
    let mode = fs::metadata(&doc.path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Append selection formats a Markdown blockquote + cleaned canonical source citation.
    let appended = store
        .append_selection(
            &owner,
            &page_key,
            "Surface scale follows monitor DPI.\n\nRetain zero-copy DMA-BUF.",
            "https://docs.rs/gpui/latest/gpui/?fbclid=trackme#dpi",
        )
        .unwrap();
    assert!(appended.content.contains("# GPUI notes"));
    assert!(
        appended
            .content
            .contains("> Surface scale follows monitor DPI.")
    );
    assert!(appended.content.contains(">\n> Retain zero-copy DMA-BUF."));
    assert!(
        appended
            .content
            .contains("> — Source: <https://docs.rs/gpui/latest/gpui>")
    );
    assert!(!appended.content.contains("fbclid"));
    assert!(!appended.content.contains("#dpi"));

    // Read back via equivalent URL with different tracking/fragment noise -> hits same note!
    let alt_key = NoteKey::for_page_url("https://docs.rs/gpui/latest/gpui#other").unwrap();
    let read_back = store.read_note(&owner, &alt_key).unwrap().unwrap();
    assert_eq!(read_back.content, appended.content);
    assert_eq!(read_back.content_sha256, appended.content_sha256);

    // Write workspace note and pin note, then list all notes.
    store
        .write_note(&owner, &ws_key, "# Shell Workspace\n- test EDID fallback\n")
        .unwrap();
    store
        .append_text(&owner, &pin_key, "- review PR #482")
        .unwrap();

    let list = store.list_notes(&owner).unwrap();
    assert_eq!(list.len(), 3);
    assert!(list.iter().any(|n| {
        matches!(&n.scope, NoteSummaryScope::Workspace { slug } if slug == "shell")
            && n.title_hint.as_deref() == Some("Shell Workspace")
    }));
    assert!(
        list.iter()
            .any(|n| matches!(&n.scope, NoteSummaryScope::Pin { pin_id: id } if *id == pin_id))
    );
    assert!(list.iter().any(|n| {
        matches!(&n.scope, NoteSummaryScope::Page { host_hint, .. } if host_hint == "docs-rs")
    }));

    // Whitespace-only note turns off `has_note` dot cleanly.
    store.write_note(&owner, &ws_key, "   \n\t\n").unwrap();
    assert!(!store.has_note(&ws_key));

    // Delete removes file and returns true once, false thereafter.
    assert!(store.delete_note(&owner, &page_key).unwrap());
    assert!(!store.has_note(&page_key));
    assert!(!store.delete_note(&owner, &page_key).unwrap());

    // Empty quote is rejected.
    assert!(matches!(
        format_selection_quote("   \n  ", "https://example.com"),
        Err(NotesError::EmptySelectionQuote)
    ));
}

#[test]
fn private_window_write_guard_blocks_silent_disk_writes_without_consent() {
    let tmp = TempDir::new().unwrap();
    let store = NotesStore::new(tmp.path().join("notes"));
    let key = NoteKey::for_page_url("https://bank.example/statement").unwrap();

    // Direct guard check.
    assert!(require_explicit_private_consent(false, false).is_ok());
    assert!(require_explicit_private_consent(true, true).is_ok());
    let err = require_explicit_private_consent(true, false).unwrap_err();
    assert!(matches!(err, NotesError::PrivateWriteRequiresConsent));
    assert_eq!(err.to_action_status(), ActionStatus::PendingDecision);

    // Silent write/append/selection in Private window MUST be refused and create NO file on disk!
    let private_no_consent = NoteAccessContext::local_owner_private(false);
    assert!(matches!(
        store.write_note(&private_no_consent, &key, "sensitive note"),
        Err(NotesError::PrivateWriteRequiresConsent)
    ));
    assert!(matches!(
        store.append_text(&private_no_consent, &key, "more"),
        Err(NotesError::PrivateWriteRequiresConsent)
    ));
    assert!(matches!(
        store.append_selection(
            &private_no_consent,
            &key,
            "Account total",
            "https://bank.example/statement"
        ),
        Err(NotesError::PrivateWriteRequiresConsent)
    ));
    assert!(!store.has_note(&key));
    assert!(!store.path_for(&key).unwrap().exists());

    // Once the human owner explicitly confirms persisting from the Private window, write succeeds.
    let private_confirmed = NoteAccessContext::local_owner_private(true);
    let written = store
        .write_note(&private_confirmed, &key, "Explicitly saved note\n")
        .unwrap();
    assert!(written.path.exists());
    assert!(store.has_note(&key));

    // Owner in Private window without write consent can still read existing note,
    // while delete requires explicit consent as a disk mutation.
    assert!(
        store
            .read_note(&private_no_consent, &key)
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        store.delete_note(&private_no_consent, &key),
        Err(NotesError::PrivateWriteRequiresConsent)
    ));
}

#[test]
fn owner_only_enforcement_rejects_external_clients_loans_and_organize_grants() {
    let tmp = TempDir::new().unwrap();
    let store = NotesStore::new(tmp.path().join("notes"));
    let owner = NoteAccessContext::local_owner();
    let key = NoteKey::for_workspace("shell").unwrap();
    store
        .write_note(&owner, &key, "# Private owner scratchpad\n")
        .unwrap();

    let non_owners = [
        (
            "external_client",
            CallerIdentity::ExternalClient {
                session_id: "sess_1".to_owned(),
                client_id: "codex-agent".to_owned(),
            },
        ),
        (
            "organize_grant",
            CallerIdentity::OrganizeGrant {
                grant_id: "org_1".to_owned(),
                label: "t3-organize".to_owned(),
            },
        ),
        (
            "loan",
            CallerIdentity::Loan {
                loan_id: "loan_1".to_owned(),
            },
        ),
    ];

    for (expected_kind, caller) in non_owners {
        // Standalone helper check.
        let err = require_owner_only(&caller).unwrap_err();
        assert!(
            matches!(&err, NotesError::OwnerOnlyDenied { caller_kind } if caller_kind == expected_kind),
            "expected OwnerOnlyDenied({expected_kind}), got {err:?}"
        );
        assert_eq!(err.to_action_status(), ActionStatus::Denied);

        // Even setting `explicit_private_consent = true` can NEVER bypass owner-only check!
        let ctx = NoteAccessContext::for_caller(caller, false, true);
        assert!(matches!(
            store.read_note(&ctx, &key),
            Err(NotesError::OwnerOnlyDenied { .. })
        ));
        assert!(matches!(
            store.has_note_authorized(&ctx, &key),
            Err(NotesError::OwnerOnlyDenied { .. })
        ));
        assert!(matches!(
            store.list_notes(&ctx),
            Err(NotesError::OwnerOnlyDenied { .. })
        ));
        assert!(matches!(
            store.write_note(&ctx, &key, "injected"),
            Err(NotesError::OwnerOnlyDenied { .. })
        ));
        assert!(matches!(
            store.append_text(&ctx, &key, "injected"),
            Err(NotesError::OwnerOnlyDenied { .. })
        ));
        assert!(matches!(
            store.append_selection(&ctx, &key, "quote", "https://example.com"),
            Err(NotesError::OwnerOnlyDenied { .. })
        ));
        assert!(matches!(
            store.delete_note(&ctx, &key),
            Err(NotesError::OwnerOnlyDenied { .. })
        ));
    }

    // Verify original note content is completely untouched.
    let intact = store.read_note(&owner, &key).unwrap().unwrap();
    assert_eq!(intact.content, "# Private owner scratchpad\n");
}
