use omasium_config::{ReadingListAssetsMode, ReadingListConfig};
use omasium_core::{BrowserState, FakeClock, MAX_FOLDER_DEPTH, OrgScope, UlidGenerator};
use omasium_extract::ExtractOptions;
use omasium_library::{
    AddBookmarkInput, BookmarkFilter, BookmarkLibrary, BookmarkToggleOutcome, LibraryError,
    NetscapeExportOptions, NetscapeParseOptions, ReadingListFilter, ReadingListManager,
    SaveReadingRequest, collect_pinned_folders_from_state, export_netscape_html, format_utc_date,
    format_utc_iso8601, parse_netscape_html,
};
use omasium_store::{ReadingStatus, Store};
use std::fs;
use std::sync::Arc;
use tempfile::TempDir;

const CHROME_EXPORT_HTML: &str = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<!-- This is an automatically generated file.
     It will be read and overwritten.
     DO NOT EDIT! -->
<META HTTP-EQUIV="Content-Type" CONTENT="text/html; charset=UTF-8">
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks</H1>
<DL><p>
    <DT><H3 ADD_DATE="1700000000" LAST_MODIFIED="1700000100" PERSONAL_TOOLBAR_FOLDER="true">Bookmarks bar</H3>
    <DL><p>
        <DT><H3 ADD_DATE="1700000010">Dev</H3>
        <DL><p>
            <DT><H3 ADD_DATE="1700000020">Wayland</H3>
            <DL><p>
                <DT><A HREF="https://wayland.freedesktop.org/?utm_source=chrome&amp;fbclid=abc123" ADD_DATE="1700000030" ICON="data:image/png;base64,iVBORw0KGgo=">Wayland &amp; Protocols</A>
            </DL><p>
        </DL><p>
        <DT><H3 ADD_DATE="1700000040">Rust</H3>
        <DL><p>
            <DT><H3 ADD_DATE="1700000050">GPUI</H3>
            <DL><p>
                <DT><A HREF="https://docs.rs/gpui/latest/gpui/" ADD_DATE="1700000060">GPUI Crate Docs</A>
            </DL><p>
        </DL><p>
    </DL><p>
    <DT><H3 ADD_DATE="1700000070">Other bookmarks</H3>
    <DL><p>
        <DT><A HREF="https://lwn.net/Articles/999/" ADD_DATE="1700000080">LWN Kernel News</A>
    </DL><p>
</DL><p>
"#;

const FIREFOX_EXPORT_HTML: &str = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<META HTTP-EQUIV="Content-Type" CONTENT="text/html; charset=UTF-8">
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks Menu</H1>
<DL><p>
    <DT><H3 ADD_DATE="1700100000" LAST_MODIFIED="1700100050" PERSONAL_TOOLBAR_FOLDER="true">Bookmarks Toolbar</H3>
    <DL><p>
        <DT><A HREF="place:sort=8&amp;maxResults=10" ADD_DATE="1700100001">Most Visited</A>
        <DT><A HREF="javascript:void(alert('xss'))" ADD_DATE="1700100002">Evil Bookmarklet</A>
        <DT><HR>
        <DT><H3 ADD_DATE="1700100010">Dev</H3>
        <DD>Core engineering links
        <DL><p>
            <DT><H3 ADD_DATE="1700100020">Wayland</H3>
            <DL><p>
                <DT><A HREF="https://wayland.app/protocols?gclid=dropme" ADD_DATE="1700100030" TAGS="wayland, compositor, linux" SHORTCUTURL="wl">Wayland Explorer &#x1F4CC;</A>
                <DD>Interactive Wayland XML protocol browser
            </DL><p>
        </DL><p>
    </DL><p>
    <DT><H3 ADD_DATE="1700100040" UNFILED_BOOKMARKS_FOLDER="true">Other Bookmarks</H3>
    <DL><p>
        <DT><A HREF="https://doc.rust-lang.org/std/" ADD_DATE="1700100050" TAGS="rust">Rust &lt;std&gt; &quot;Docs&quot; &#39;2024&#39;</A>
    </DL><p>
</DL>
"#;

const ARC_DEEP_EXPORT_HTML: &str = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<meta http-equiv="Content-Type" content="text/html; charset=UTF-8">
<title>Arc Export</title>
<dl><p>
  <dt><h3>Dev</h3>
  <dl><p>
    <dt><h3>Wayland</h3>
    <dl><p>
      <dt><a href="https://wayland.freedesktop.org/docs" add_date="1700200001">Wayland Docs</a>
      <dt><h3>Protocols</h3>
      <dl><p>
        <dt><h3>DMA-BUF</h3>
        <dl><p>
          <dt><a href="https://docs.kernel.org/driver-api/dma-buf.html" add_date="1700200002">Linux DMA-BUF Spec</a>
          <dt><a href="https://registry.khronos.org/vulkan/" add_date="1700200003">Vulkan Registry</a>
        </dl><p>
      </dl><p>
    </dl><p>
  </dl><p>
  <dt><h3>Rust</h3>
  <dl><p>
    <dt><h3>GPUI</h3>
    <dl><p>
      <dt><a href="https://github.com/zed-industries/zed" add_date="1700200004">Zed / GPUI Repo</a>
    </dl><p>
  </dl><p>
</dl><p>
"#;

const VIVALDI_EXPORT_HTML: &str = "\u{FEFF}<!DOCTYPE NETSCAPE-Bookmark-file-1>
<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks</H1>
<DL><p>
    <DT><H3 ADD_DATE=\"1700300000\" SPEEDDIAL=\"true\">Speed Dial</H3>
    <DL><p>
        <DT><A HREF=\"https://vivaldi.com/?msclkid=track1\" ADD_DATE=\"1700300010\" NICKNAME=\"viv\" DESCRIPTION=\"Vivaldi Home\">Vivaldi Browser</A>
        <DT><H3 ADD_DATE=\"1700300020\">Tools</H3>
        <DL><p>
            <DT><A HREF=\"https://crates.io/crates/rusqlite\" ADD_DATE=\"1700300030\">rusqlite &mdash; crates.io</A>
        </DL><p>
    </DL><p>
</DL><p>
";

fn setup_store_with_main_profile() -> (Store, BrowserState) {
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock);
    let mut store = Store::open_in_memory("test-node").unwrap();
    store.save_session_snapshot(&state).unwrap();
    (store, state)
}

#[test]
fn netscape_import_chrome_firefox_arc_vivaldi_with_path_tags_and_safety() {
    let (_store, state) = setup_store_with_main_profile();
    let main_profile = state.default_profile_id();
    let mut ulids = UlidGenerator::with_seed(100);

    // 1. Chrome (unwrap browser root folders = true -> `dev/wayland`, `rust/gpui`)
    let mut chrome_opts = NetscapeParseOptions::new(main_profile, 1_797_465_600_000);
    chrome_opts.unwrap_browser_root_folders = true;
    let chrome = parse_netscape_html(CHROME_EXPORT_HTML, &chrome_opts, &mut ulids).unwrap();
    assert_eq!(chrome.saved_bookmarks.len(), 3);
    assert_eq!(chrome.saved_bookmarks[0].path_tag, "dev/wayland");
    assert_eq!(chrome.saved_bookmarks[0].title, "Wayland & Protocols");
    assert_eq!(
        chrome.saved_bookmarks[0].url,
        "https://wayland.freedesktop.org/"
    );
    assert_eq!(chrome.saved_bookmarks[1].path_tag, "rust/gpui");
    assert_eq!(chrome.saved_bookmarks[2].path_tag, "");
    assert_eq!(chrome.cold_folders.len(), 2); // Dev, Rust
    assert_eq!(chrome.top_level_pins.len(), 1); // LWN

    // 2. Firefox (skips `place:` and `javascript:`, keeps `TAGS`, `<DD>`, entities)
    let mut ff_opts = NetscapeParseOptions::new(main_profile, 1_797_465_600_000);
    ff_opts.unwrap_browser_root_folders = true;
    let ff = parse_netscape_html(FIREFOX_EXPORT_HTML, &ff_opts, &mut ulids).unwrap();
    assert_eq!(ff.skipped.len(), 2);
    assert!(ff.skipped.iter().any(|s| s.href.starts_with("place:")));
    assert!(ff.skipped.iter().any(|s| s.href.starts_with("javascript:")));
    assert_eq!(ff.saved_bookmarks.len(), 2);
    assert_eq!(ff.saved_bookmarks[0].path_tag, "dev/wayland");
    assert_eq!(ff.saved_bookmarks[0].url, "https://wayland.app/protocols");
    assert_eq!(
        ff.saved_bookmarks[0].tags,
        vec!["wayland", "compositor", "linux"]
    );
    assert_eq!(
        ff.saved_bookmarks[0].description.as_deref(),
        Some("Interactive Wayland XML protocol browser")
    );
    assert!(ff.saved_bookmarks[0].title.contains('\u{1F4CC}'));
    assert_eq!(ff.saved_bookmarks[1].title, "Rust <std> \"Docs\" '2024'");

    // 3. Vivaldi (BOM, Speed Dial unwrap, msclkid stripped, `&mdash;` decoded)
    let mut viv_opts = NetscapeParseOptions::new(main_profile, 1_797_465_600_000);
    viv_opts.unwrap_browser_root_folders = true;
    let viv = parse_netscape_html(VIVALDI_EXPORT_HTML, &viv_opts, &mut ulids).unwrap();
    assert_eq!(viv.saved_bookmarks.len(), 2);
    assert_eq!(viv.saved_bookmarks[0].url, "https://vivaldi.com/");
    assert_eq!(
        viv.saved_bookmarks[0].description.as_deref(),
        Some("Vivaldi Home")
    );
    assert_eq!(viv.saved_bookmarks[1].path_tag, "tools");
    assert_eq!(viv.saved_bookmarks[1].title, "rusqlite \u{2014} crates.io");

    // 4. Reject non-bookmark garbage text cleanly.
    let err = parse_netscape_html("just plain text without markup", &chrome_opts, &mut ulids)
        .unwrap_err();
    assert!(matches!(err, LibraryError::InvalidBookmarkHtml { .. }));
}

#[test]
fn arc_depth_gt_2_gracefully_flattens_into_depth_2_cold_folders_and_restores_into_browser_state() {
    let clock = Arc::new(FakeClock::default());
    let mut state = BrowserState::with_clock(clock);
    let main_profile = state.default_profile_id();
    let win = state.create_window(None).unwrap();
    let mut ulids = UlidGenerator::with_seed(200);

    let opts = NetscapeParseOptions::new(main_profile, 1_797_465_600_000);
    let parsed = parse_netscape_html(ARC_DEEP_EXPORT_HTML, &opts, &mut ulids).unwrap();

    // Lossless flattened `SavedBookmark` entries retain FULL 4-level path tags!
    assert_eq!(parsed.saved_bookmarks.len(), 4);
    assert_eq!(parsed.flattened_deep_folders, 2); // Protocols (depth 3) + DMA-BUF (depth 4)
    assert_eq!(parsed.flattened_deep_bookmarks, 2); // DMA-BUF Spec + Vulkan Registry
    let paths: Vec<&str> = parsed
        .saved_bookmarks
        .iter()
        .map(|b| b.path_tag.as_str())
        .collect();
    assert_eq!(
        paths,
        vec![
            "dev/wayland",
            "dev/wayland/protocols/dma-buf",
            "dev/wayland/protocols/dma-buf",
            "rust/gpui",
        ]
    );

    // Every `ColdFolderRestoreSpec` strictly obeys depth <= 2 and retains all 4 pins without data loss!
    assert_eq!(parsed.cold_folders.len(), 2);
    let dev_spec = &parsed.cold_folders[0];
    assert_eq!(dev_spec.title, "Dev");
    assert_eq!(dev_spec.child_folders.len(), 1);
    let wayland_spec = &dev_spec.child_folders[0];
    assert_eq!(wayland_spec.title, "Wayland");
    assert!(
        wayland_spec.child_folders.is_empty(),
        "depth-2 folder MUST NOT contain depth-3 child_folders"
    );
    assert_eq!(wayland_spec.pins.len(), 3); // Wayland Docs + flattened DMA-BUF Spec + Vulkan Registry

    // Feed directly into `omasium-core::BrowserState::restore_cold_folder`!
    for spec in &parsed.cold_folders {
        let restored = state
            .restore_cold_folder(OrgScope::Window(win), spec)
            .unwrap();
        for fid in &restored.all_folder_ids {
            let depth = state.folder_depth(*fid).unwrap();
            assert!(depth <= MAX_FOLDER_DEPTH);
        }
    }
    state.validate_invariants().unwrap();
    // Zero live tabs created (0 MiB cold storage!).
    assert!(state.tabs().is_empty());

    // Live Pinned Folders export cleanly back to valid Netscape HTML!
    let (live_folders, live_pins) =
        collect_pinned_folders_from_state(&state, OrgScope::Window(win));
    assert_eq!(live_folders.len(), 2);
    assert!(live_pins.is_empty());

    let exported = export_netscape_html(
        &[],
        &live_folders,
        &live_pins,
        &NetscapeExportOptions {
            title: "Pinned Folders".into(),
            exported_at_secs: 1_797_465_600,
            group_pinned_and_saved: true,
        },
    );
    assert!(exported.contains("<!DOCTYPE NETSCAPE-Bookmark-file-1>"));
    assert!(exported.contains("<H3 ADD_DATE=\"1797465600\" LAST_MODIFIED=\"1797465600\">Dev</H3>"));
    assert!(exported.contains("Linux DMA-BUF Spec"));
    assert!(exported.contains("Zed / GPUI Repo"));
}

#[test]
fn bookmarks_store_persistence_search_toggle_and_deterministic_1_to_1_export_round_trip() {
    let (mut store, state) = setup_store_with_main_profile();
    let main_profile = state.default_profile_id();
    let mut lib = BookmarkLibrary::with_seed(300);

    // 1. Import Chrome + Firefox bookmarks into SQLite store.
    let mut opts = NetscapeParseOptions::new(main_profile, 1_797_465_600_000);
    opts.unwrap_browser_root_folders = true;
    let first = lib
        .import_netscape_html(&mut store, CHROME_EXPORT_HTML, &opts)
        .unwrap();
    assert_eq!(first.inserted_count, 3);
    assert_eq!(first.updated_count, 0);

    // Re-importing same HTML deduplicates cleanly without creating duplicate rows!
    let second = lib
        .import_netscape_html(&mut store, CHROME_EXPORT_HTML, &opts)
        .unwrap();
    assert_eq!(second.inserted_count, 0);
    assert_eq!(second.updated_count, 3);
    assert_eq!(
        lib.list_bookmarks(&store, &BookmarkFilter::default())
            .unwrap()
            .len(),
        3
    );

    // 2. Add bookmark with special HTML characters & path tag `dev/wayland`, and test Private guard.
    let mut priv_input = AddBookmarkInput::new(
        main_profile,
        "https://secret.example.com/a?x=1&y=2",
        "Private <Secret> & \"Quoted\"",
        1_797_465_601_000,
    );
    priv_input.is_private = true;
    priv_input.explicit_private_consent = false;
    assert!(matches!(
        lib.add_bookmark(&mut store, priv_input.clone()),
        Err(LibraryError::PrivateWriteRequiresConsent)
    ));

    let mut special_input = AddBookmarkInput::new(
        main_profile,
        "https://example.org/docs?a=1&b=2&utm_campaign=drop",
        "C++ & Rust <Guide> \"2026\" 'Fast'",
        1_797_465_602_000,
    );
    special_input.path = Some("Dev / Wayland".into());
    special_input.tags = vec!["systems".into(), "graphics".into()];
    let added = lib.add_bookmark(&mut store, special_input).unwrap();
    assert_eq!(added.path_tag, "dev/wayland");
    assert_eq!(added.url, "https://example.org/docs?a=1&b=2");

    // 3. Filter by path prefix (`dev` matches `dev/wayland` only) & ranked search.
    let dev_only = lib
        .list_bookmarks(
            &store,
            &BookmarkFilter {
                path_prefix: Some("dev".into()),
                ..BookmarkFilter::default()
            },
        )
        .unwrap();
    assert_eq!(dev_only.len(), 2);

    let hits = lib
        .search_bookmarks(&store, "gpui docs", &BookmarkFilter::default(), 10)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].bookmark.path_tag, "rust/gpui");

    // 4. Deterministic 1:1 Netscape HTML export & lossless re-import round-trip!
    let export_opts = NetscapeExportOptions {
        title: "Omasium <Export> & Archive".into(),
        exported_at_secs: 1_797_465_605,
        group_pinned_and_saved: true,
    };
    let html_a = lib
        .export_netscape_html(&store, &BookmarkFilter::default(), &[], &[], &export_opts)
        .unwrap();
    let html_b = lib
        .export_netscape_html(&store, &BookmarkFilter::default(), &[], &[], &export_opts)
        .unwrap();
    assert_eq!(html_a, html_b, "Netscape export must be deterministic");
    assert!(html_a.contains("Omasium &lt;Export&gt; &amp; Archive"));
    assert!(html_a.contains("HREF=\"https://example.org/docs?a=1&amp;b=2\""));
    assert!(html_a.contains("C++ &amp; Rust &lt;Guide&gt; \"2026\" 'Fast'"));

    let mut roundtrip_ulids = UlidGenerator::with_seed(301);
    let reparsed = parse_netscape_html(
        &html_a,
        &NetscapeParseOptions::new(main_profile, 1_797_465_610_000),
        &mut roundtrip_ulids,
    )
    .unwrap();
    assert_eq!(reparsed.saved_bookmarks.len(), 4);
    let rt_special = reparsed
        .saved_bookmarks
        .iter()
        .find(|b| b.url == "https://example.org/docs?a=1&b=2")
        .expect("round-tripped special bookmark");
    assert_eq!(rt_special.title, "C++ & Rust <Guide> \"2026\" 'Fast'");
    assert_eq!(rt_special.path_tag, "dev/wayland");
    assert_eq!(rt_special.tags, vec!["systems", "graphics"]);

    // 5. `Ctrl+D` toggle removes existing bookmark via tombstone, then re-adds on second press!
    let toggle_input = AddBookmarkInput::new(
        main_profile,
        "https://docs.rs/gpui/latest/gpui/",
        "GPUI Crate Docs",
        1_797_465_620_000,
    );
    let removed = lib
        .toggle_bookmark(&mut store, toggle_input.clone())
        .unwrap();
    assert!(matches!(removed, BookmarkToggleOutcome::Removed(_)));
    assert_eq!(store.count_tombstones("bookmarks").unwrap(), 1);
    let re_saved = lib.toggle_bookmark(&mut store, toggle_input).unwrap();
    assert!(matches!(re_saved, BookmarkToggleOutcome::Saved(_)));
}

#[test]
fn reading_list_markdown_frontmatter_collision_safety_private_guard_fts5_and_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let reading_dir = tmp.path().join("reading");
    let mut store = Store::open_in_memory("test-node").unwrap();

    let cfg = ReadingListConfig {
        dir: reading_dir.to_string_lossy().into_owned(),
        filename: "{date}-{slug}.md".into(),
        assets: ReadingListAssetsMode::Local,
        max_assets_mb: 16,
        open_in_reader: true,
    };
    let mut manager = ReadingListManager::with_seed(&reading_dir, cfg.clone(), 400);

    // Known UTC timestamp: 2026-12-16T10:42:00Z = 1_797_417_720_000 ms
    let ts_ms: i64 = 1_797_417_720_000;
    assert_eq!(format_utc_date(ts_ms), "2026-12-16");
    assert_eq!(format_utc_iso8601(ts_ms), "2026-12-16T10:42:00Z");

    let sample_html = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <title>Zero-Copy DMA-BUF Composition on Wayland</title>
  <meta name="author" content="Elena Lindqvist">
  <meta property="article:published_time" content="2026-12-12">
  <link rel="canonical" href="https://wayland.freedesktop.org/notes/dmabuf-zero-copy">
</head>
<body>
  <article>
    <h1>Zero-Copy DMA-BUF Composition on Wayland</h1>
    <p>Importing single-plane Vulkan DMA-BUF surfaces directly into GPUI eliminates
       CPU readbacks and keeps compositor frame pacing locked at 120Hz on Asahi Linux.</p>
    <p>Explicit sync fences coordinate producer and consumer queues cleanly across
       isolated Chromium renderer processes without stalling main-thread input.</p>
    <figure>
      <img src="https://wayland.freedesktop.org/fig1.png" alt="DMA-BUF pipeline">
      <figcaption>Zero-copy pipeline</figcaption>
    </figure>
  </article>
</body>
</html>"#;

    let extract_opts = ExtractOptions {
        base_url: Some("https://wayland.freedesktop.org/notes/dmabuf-zero-copy".into()),
        ..ExtractOptions::default()
    };

    // 1. Private-window consent guard: MUST refuse without explicit consent (zero disk or DB writes!).
    let denied_req = SaveReadingRequest::private_window(
        "https://wayland.freedesktop.org/notes/dmabuf-zero-copy",
        ts_ms,
        false,
    );
    assert!(matches!(
        manager.save_html(&mut store, sample_html, &extract_opts, denied_req),
        Err(LibraryError::PrivateWriteRequiresConsent)
    ));
    assert!(!reading_dir.exists());
    assert!(store.list_reading_items().unwrap().is_empty());

    // 2. Normal save -> writes plain UTF-8 `.md` with YAML frontmatter + indexes into `reading_fts`.
    let mut req1 = SaveReadingRequest::new(
        "https://wayland.freedesktop.org/notes/dmabuf-zero-copy?utm_source=hn",
        ts_ms,
    );
    req1.tags = vec!["wayland".into(), "graphics".into(), "dmabuf".into()];
    req1.workspace_name = Some("shell".into());
    req1.profile_name = Some("Main".into());

    let entry1 = manager
        .save_html(&mut store, sample_html, &extract_opts, req1)
        .unwrap();
    assert_eq!(
        entry1.file_name,
        "2026-12-16-zero-copy-dma-buf-composition-on-wayland.md"
    );
    assert!(entry1.file_path.exists());
    assert_eq!(entry1.status, ReadingStatus::Unread);
    assert!(entry1.word_count >= 30);
    assert_eq!(entry1.reading_minutes, 1);

    let doc1 = manager.read_document(&store, entry1.id).unwrap();
    assert_eq!(doc1.frontmatter.id, format!("rl_{}", entry1.id));
    assert_eq!(
        doc1.frontmatter.title,
        "Zero-Copy DMA-BUF Composition on Wayland"
    );
    assert_eq!(doc1.frontmatter.author.as_deref(), Some("Elena Lindqvist"));
    assert_eq!(doc1.frontmatter.published.as_deref(), Some("2026-12-12"));
    assert_eq!(doc1.frontmatter.saved_at, "2026-12-16T10:42:00Z");
    assert_eq!(doc1.frontmatter.workspace.as_deref(), Some("shell"));
    assert_eq!(doc1.frontmatter.profile.as_deref(), Some("Main"));
    assert_eq!(doc1.frontmatter.tags, vec!["wayland", "graphics", "dmabuf"]);
    assert!(doc1.body_markdown.contains("Vulkan DMA-BUF"));

    // 3. Collision-safe filename + Private window WITH explicit consent (omits workspace/profile!).
    let mut priv_ok = SaveReadingRequest::private_window(
        "https://wayland.freedesktop.org/notes/dmabuf-zero-copy",
        ts_ms + 1000,
        true,
    );
    priv_ok.workspace_name = Some("secret-ws".into());
    priv_ok.profile_name = Some("Private".into());
    priv_ok.assets_override = Some(ReadingListAssetsMode::None);

    let entry2 = manager
        .save_html(&mut store, sample_html, &extract_opts, priv_ok)
        .unwrap();
    assert_eq!(
        entry2.file_name,
        "2026-12-16-zero-copy-dma-buf-composition-on-wayland-2.md"
    );
    assert!(entry2.file_path.exists());
    let doc2 = manager.read_document(&store, entry2.id).unwrap();
    assert!(
        doc2.frontmatter.workspace.is_none(),
        "Private save must omit workspace metadata"
    );
    assert!(
        doc2.frontmatter.profile.is_none(),
        "Private save must omit profile metadata"
    );
    assert!(
        doc2.body_markdown.contains("[Image: DMA-BUF pipeline]"),
        "assets = none must replace images with [Image: alt]"
    );

    // 4. Scroll progress updates SQLite status (`Unread -> Reading`) WITHOUT rewriting `.md`!
    let raw_before_scroll = fs::read_to_string(&entry1.file_path).unwrap();
    let updated = manager
        .update_scroll_progress(&mut store, entry1.id, 35.0, (ts_ms + 2000) as u64)
        .unwrap();
    assert_eq!(updated.status, ReadingStatus::Reading);
    assert!((updated.scroll_pct - 35.0).abs() < 1e-4);
    assert_eq!(
        fs::read_to_string(&entry1.file_path).unwrap(),
        raw_before_scroll
    );

    // 5. Mark archived & filter lists by status (`Unread` vs `Archived`).
    let archived = manager
        .mark_archived(&mut store, entry1.id, (ts_ms + 3000) as u64)
        .unwrap();
    assert_eq!(archived.status, ReadingStatus::Archived);

    let unread_list = manager
        .list_items(
            &store,
            &ReadingListFilter {
                status: Some(ReadingStatus::Unread),
                tag: None,
            },
        )
        .unwrap();
    assert_eq!(unread_list.len(), 1);
    assert_eq!(unread_list[0].id, entry2.id);

    let archived_list = manager
        .list_items(
            &store,
            &ReadingListFilter {
                status: Some(ReadingStatus::Archived),
                tag: None,
            },
        )
        .unwrap();
    assert_eq!(archived_list.len(), 1);
    assert_eq!(archived_list[0].id, entry1.id);

    // 6. Full-text FTS5 search (`reading_fts`) finds both archived and unread articles!
    let fts_hits = manager.search(&store, "compositor", 10).unwrap();
    assert_eq!(fts_hits.len(), 2);

    // 7. Delete removes BOTH `.md` file on disk AND SQLite row + `reading_fts` entry!
    assert!(
        manager
            .delete_item(&mut store, entry1.id, (ts_ms + 4000) as u64)
            .unwrap()
    );
    assert!(!entry1.file_path.exists());
    assert!(manager.get_item(&store, entry1.id).unwrap().is_none());
    assert_eq!(store.count_tombstones("reading_list").unwrap(), 1);
    let after_delete_hits = manager.search(&store, "compositor", 10).unwrap();
    assert_eq!(after_delete_hits.len(), 1);
    assert_eq!(after_delete_hits[0].entry.id, entry2.id);

    // 8. Reindex from disk picks up external edits into `reading_fts` and soft-deletes removed files!
    let mut edited = fs::read_to_string(&entry2.file_path).unwrap();
    edited.push_str("\nAdded external annotation mentioning zram_reclaim_token.\n");
    fs::write(&entry2.file_path, edited).unwrap();

    let report = manager
        .reindex_from_disk(&mut store, (ts_ms + 5000) as u64)
        .unwrap();
    assert_eq!(report.indexed_files, 1);
    assert_eq!(report.updated_files, 1);
    assert_eq!(report.removed_missing_files, 0);
    let edit_hits = manager.search(&store, "zram_reclaim_token", 10).unwrap();
    assert_eq!(edit_hits.len(), 1);
    assert_eq!(edit_hits[0].entry.id, entry2.id);

    // Remove remaining file externally -> reindex soft-deletes index + FTS5!
    fs::remove_file(&entry2.file_path).unwrap();
    let report2 = manager
        .reindex_from_disk(&mut store, (ts_ms + 6000) as u64)
        .unwrap();
    assert_eq!(report2.removed_missing_files, 1);
    assert!(
        manager
            .search(&store, "zram_reclaim_token", 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn netscape_combined_pinned_and_saved_export_and_empty_file_handling() {
    let (_store, state) = setup_store_with_main_profile();
    let main_profile = state.default_profile_id();
    let mut ulids = UlidGenerator::with_seed(500);

    // Valid empty Netscape file parses cleanly with 0 items.
    let empty_html = "<!DOCTYPE NETSCAPE-Bookmark-file-1><DL><p></DL><p>";
    let empty_parsed = parse_netscape_html(
        empty_html,
        &NetscapeParseOptions::new(main_profile, 1_797_465_600_000),
        &mut ulids,
    )
    .unwrap();
    assert!(empty_parsed.saved_bookmarks.is_empty());
    assert!(empty_parsed.cold_folders.is_empty());

    // Combined Saved Bookmarks + Pinned Folders export wraps cleanly without folder collision.
    let chrome = parse_netscape_html(
        CHROME_EXPORT_HTML,
        &NetscapeParseOptions {
            unwrap_browser_root_folders: true,
            ..NetscapeParseOptions::new(main_profile, 1_797_465_600_000)
        },
        &mut ulids,
    )
    .unwrap();

    let combined = export_netscape_html(
        &chrome.saved_bookmarks,
        &chrome.cold_folders,
        &chrome.top_level_pins,
        &NetscapeExportOptions {
            title: "Combined Backup".into(),
            exported_at_secs: 1_797_465_600,
            group_pinned_and_saved: true,
        },
    );
    assert!(combined.contains("PERSONAL_TOOLBAR_FOLDER=\"true\">Pinned Folders</H3>"));
    assert!(combined.contains(">Saved Bookmarks</H3>"));
    assert!(combined.contains("Wayland &amp; Protocols"));
}
