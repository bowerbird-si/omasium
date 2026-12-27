use omasium::text_input::{
    CompositionBoundary, CompositionRangeSnapshot, FocusController, FocusOwner, ImeCommand,
    KeyDownPlan, KeyModifiers, PageImeState, PageRect, SelectionSnapshot, Utf16Range, ViewRect,
    event_flags, is_reserved_browser_shortcut, plan_key_down, plan_key_up,
    platform_text_handler_will_insert, slice_utf16, utf16_len,
};

#[test]
fn no_double_text_across_layouts_dead_keys_altgr_and_repeat() {
    let mut ime = PageImeState::default();
    ime.on_document_changed(1);

    // Helper simulating GPUI's Wayland key dispatch followed by EntityInputHandler.
    let simulate_printable = |ime: &mut PageImeState,
                              key: &str,
                              key_char: &str,
                              mods: KeyModifiers|
     -> (bool, Option<ImeCommand>) {
        let plan = plan_key_down(key, Some(key_char), mods, true);
        let emit_char = match plan {
            KeyDownPlan::SendKey(ref k) => k.emit_char,
            KeyDownPlan::Ignore => false,
        };
        let ime_cmd = if platform_text_handler_will_insert(Some(key_char), mods, true) {
            Some(ime.replace_text(None, key_char))
        } else {
            None
        };
        (emit_char, ime_cmd)
    };

    // Regular ASCII typing: never synthesizes both CHAR and CommitText.
    let (emit_char, cmd) = simulate_printable(&mut ime, "a", "a", KeyModifiers::default());
    assert!(!emit_char);
    assert!(matches!(cmd, Some(ImeCommand::CommitText { ref text, .. }) if text == "a"));

    // Key repeat: sets repeat flag and still delivers text once via IME.
    let repeat_mods = KeyModifiers {
        repeat: true,
        ..Default::default()
    };
    let plan = plan_key_down("a", Some("a"), repeat_mods, true);
    assert!(matches!(
        plan,
        KeyDownPlan::SendKey(ref k)
            if k.repeat && !k.emit_char && (k.modifiers & event_flags::IS_REPEAT) != 0
    ));
    assert!(platform_text_handler_will_insert(
        Some("a"),
        repeat_mods,
        true
    ));

    // Dead-key sequence: dead_acute marks "´", then 'e' composes "é" once.
    let mark = ime.replace_and_mark_text(None, "´", None);
    assert!(matches!(mark, ImeCommand::SetComposition { ref text, .. } if text == "´"));
    let dead_down = plan_key_down("dead_acute", None, KeyModifiers::default(), true);
    assert!(matches!(dead_down, KeyDownPlan::SendKey(ref k) if !k.emit_char));
    let (emit_char, commit_e) =
        simulate_printable(&mut ime, "eacute", "é", KeyModifiers::default());
    assert!(!emit_char);
    assert!(matches!(commit_e, Some(ImeCommand::CommitText { ref text, .. }) if text == "é"));
    assert_eq!(ime.marked_text_range(), None);

    // AltGr (ISO_Level3_Shift): delivers '€' once via text handler.
    let (emit_char, commit_euro) =
        simulate_printable(&mut ime, "EuroSign", "€", KeyModifiers::default());
    assert!(!emit_char);
    assert!(matches!(commit_euro, Some(ImeCommand::CommitText { ref text, .. }) if text == "€"));

    // Emulated Ctrl+Alt AltGr: GPUI does not invoke text handler, so helper emits CHAR once.
    let ctrl_alt = KeyModifiers {
        control: true,
        alt: true,
        ..Default::default()
    };
    assert!(!platform_text_handler_will_insert(
        Some("€"),
        ctrl_alt,
        true
    ));
    let altgr_plan = plan_key_down("e", Some("€"), ctrl_alt, true);
    assert!(matches!(
        altgr_plan,
        KeyDownPlan::SendKey(ref k)
            if k.emit_char && k.text == "€" && (k.modifiers & event_flags::ALTGR_DOWN) != 0
    ));

    // Second keyboard layout (Cyrillic/Greek/German): key_char inserted once, shortcuts still reserved.
    for (key, ch) in [("l", "д"), ("a", "α"), ("u", "ü")] {
        let (emit_char, cmd) = simulate_printable(&mut ime, key, ch, KeyModifiers::default());
        assert!(!emit_char);
        assert!(matches!(cmd, Some(ImeCommand::CommitText { ref text, .. }) if text == ch));
    }

    // Direct browser shortcuts stay reserved, while Ctrl+Space passes through untouched.
    let ctrl = KeyModifiers {
        control: true,
        ..Default::default()
    };
    assert!(is_reserved_browser_shortcut("l", ctrl));
    assert!(is_reserved_browser_shortcut("r", ctrl));
    assert!(is_reserved_browser_shortcut("w", ctrl));
    assert!(is_reserved_browser_shortcut("q", ctrl));
    assert!(!is_reserved_browser_shortcut("space", ctrl));
    let ctrl_space = plan_key_down("space", Some(" "), ctrl, true);
    assert!(matches!(
        ctrl_space,
        KeyDownPlan::SendKey(ref k)
            if k.key == "space" && !k.emit_char && (k.modifiers & event_flags::CONTROL_DOWN) != 0
    ));

    // Keyup never synthesizes characters.
    let up = plan_key_up("a", KeyModifiers::default());
    assert!(!up.down && !up.emit_char && up.text.is_empty());
}

#[test]
fn utf16_ranges_and_measured_bounds_translate_cleanly() {
    let sample = "café 🦀 日本語";
    // c(1) a(1) f(1) é(1) ' '(1) 🦀(2) ' '(1) 日(1) 本(1) 語(1) = 11 UTF-16 units
    assert_eq!(utf16_len(sample), 11);
    let (emoji, adj) = slice_utf16(sample, Utf16Range::new(5, 7));
    assert_eq!(emoji, "🦀");
    assert_eq!(adj, Utf16Range::new(5, 7));

    let mut ime = PageImeState::default();
    ime.on_document_changed(2);
    let _ = ime.replace_and_mark_text(None, "🦀日", Some(Utf16Range::collapsed(3)));
    assert_eq!(ime.marked_text_range(), Some(Utf16Range::new(0, 3)));
    assert_eq!(
        ime.text_for_range(Utf16Range::new(0, 2)),
        Some(("🦀".into(), Utf16Range::new(0, 2)))
    );

    ime.on_composition_range_changed(
        2,
        CompositionRangeSnapshot {
            range: Utf16Range::new(0, 3),
            character_bounds: vec![
                ViewRect {
                    x: 10,
                    y: 24,
                    width: 16,
                    height: 22,
                },
                ViewRect {
                    x: 10,
                    y: 24,
                    width: 16,
                    height: 22,
                },
                ViewRect {
                    x: 26,
                    y: 24,
                    width: 18,
                    height: 22,
                },
            ],
        },
    );

    // Different measured page rectangles (e.g. rail folded vs open).
    let folded = PageRect::new(0.0, 42.0, 960.0, 598.0);
    let with_rail = PageRect::new(240.0, 42.0, 720.0, 598.0);
    assert_eq!(
        ime.bounds_for_range(Utf16Range::collapsed(2), folded),
        Some(PageRect::new(26.0, 66.0, 18.0, 22.0))
    );
    assert_eq!(
        ime.bounds_for_range(Utf16Range::collapsed(2), with_rail),
        Some(PageRect::new(266.0, 66.0, 18.0, 22.0))
    );
    assert_eq!(
        ime.character_index_for_point(270.0, 70.0, with_rail),
        Some(2)
    );
}

#[test]
fn focus_transfer_overlay_address_popup_and_password_masking() {
    let mut fc = FocusController::new(true);
    let mut ime = PageImeState::default();
    ime.on_document_changed(1);
    let _ = fc.on_document_committed(1, false);
    let _ = fc.focus_page(1);

    // Password-masked selection never exposes text through text_for_range.
    assert!(ime.on_selection_changed(
        1,
        SelectionSnapshot {
            range: Some(Utf16Range::new(0, 8)),
            selected_text: None,
            password_masked: true,
        }
    ));
    assert!(ime.is_password_masked());
    assert_eq!(ime.text_for_range(Utf16Range::new(0, 4)), None);

    // Start composing, then open an overlay: suspends page input & finishes composition.
    let _ = ime.replace_and_mark_text(None, "かな", None);
    let suspend = fc.open_overlay(ime.is_composing());
    assert_eq!(suspend.owner, FocusOwner::Overlay);
    assert_eq!(suspend.cef_focus, Some(false));
    assert_eq!(suspend.composition, CompositionBoundary::Finish);
    assert!(!suspend.page_input_enabled);
    assert!(ime.unmark_text().is_some());
    // Second unmark (e.g. Wayland Leave) is idempotent.
    assert!(ime.unmark_text().is_none());

    // Closing overlay while still on document 1 restores Page focus.
    let resume = fc.restore_from_chrome(FocusOwner::Overlay);
    assert_eq!(resume.owner, FocusOwner::Page);
    assert_eq!(resume.cef_focus, Some(true));
    assert!(resume.restored_web_target);

    // Popup focus suspended by overlay, then popup closes -> restoration rejected.
    let _ = fc.focus_popup(1, true);
    let _ = fc.open_overlay(false);
    let _ = fc.set_popup_open(false, false);
    let resume = fc.restore_from_chrome(FocusOwner::Overlay);
    assert!(!resume.restored_web_target);
    assert_eq!(resume.owner, FocusOwner::None);
}

#[cfg(feature = "cef")]
mod cef_live {
    use std::io::{BufReader, Read};
    use std::net::Shutdown;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use omasium::text_input::{
        CompositionRangeSnapshot, EditCommand, ImeCommand, ImeUnderline, KeyInput,
        SelectionSnapshot, TextDrag, UnderlineStyle, Utf16Range, event_flags, utf16_len,
    };
    use omasium::{Control, Event, Input, PageLayout, Route, Update, pixel_bytes, receive, send};

    const HELPER: &str = env!("CARGO_BIN_EXE_omasium-cef");

    struct HeadlessHelper {
        socket: UnixStream,
        reader: BufReader<UnixStream>,
        child: Child,
        _profile: tempfile::TempDir,
        document: u64,
        last_selection: Option<SelectionSnapshot>,
        last_composition: Option<CompositionRangeSnapshot>,
        last_title: String,
    }

    impl HeadlessHelper {
        fn start(route: Route) -> Self {
            let profile = tempfile::Builder::new()
                .prefix("omasium-ime-test-")
                .tempdir_in("/tmp")
                .unwrap();
            let root = profile.path();
            let (socket, peer) = UnixStream::pair().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let reader = BufReader::new(socket.try_clone().unwrap());
            let viewport = PageLayout::from_view(1, 800, 600, 1.0);
            send(&socket, &(route.clone(), viewport)).unwrap();

            let mut cmd = Command::new(Path::new(HELPER));
            cmd.env("HOME", root)
                .env("TMPDIR", root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_STATE_HOME", root.join("state"))
                .env("LANGUAGE", "en_US")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .env_remove("LD_LIBRARY_PATH")
                .args([
                    "--live",
                    "--disable-background-networking",
                    "--disable-component-update",
                    "--disable-sync",
                    "--no-first-run",
                    "--ozone-platform=headless",
                    "--disable-gpu",
                ])
                .stdin(Stdio::from(OwnedFd::from(peer)))
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            let child = cmd.spawn().unwrap();
            let mut helper = Self {
                socket,
                reader,
                child,
                _profile: profile,
                document: 0,
                last_selection: None,
                last_composition: None,
                last_title: String::new(),
            };
            helper.wait_for_paint(1, route);
            helper
        }

        fn send_cmd(&self, command: Control) {
            send(&self.socket, &command).unwrap();
        }

        fn send_input(&self, input: Input) {
            self.send_cmd(Control::Input {
                document: self.document,
                layout_revision: 1,
                input,
            });
        }

        fn next_event(&mut self) -> Option<Event> {
            let event: Event = match receive(&mut self.reader) {
                Ok(event) => event,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return None;
                }
                Err(err) => panic!("unexpected helper IPC error: {err}"),
            };
            if let Update::Paint { width, height, .. } = event.kind {
                let mut discard = vec![0u8; pixel_bytes(width, height).unwrap()];
                self.reader.read_exact(&mut discard).unwrap();
            }
            match &event.kind {
                Update::Committed(_) => {
                    self.document = event.document;
                    self.last_selection = None;
                    self.last_composition = None;
                }
                Update::Title(t) => self.last_title = t.clone(),
                Update::Selection(s) => self.last_selection = Some(s.clone()),
                Update::CompositionRange(c) => self.last_composition = Some(c.clone()),
                _ => {}
            }
            Some(event)
        }

        fn wait_until(&mut self, timeout: Duration, mut pred: impl FnMut(&Event) -> bool) -> Event {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if let Some(event) = self.next_event()
                    && pred(&event)
                {
                    return event;
                }
            }
            panic!(
                "timed out waiting for expected CEF event (doc={}, last_selection={:?}, last_comp={:?})",
                self.document, self.last_selection, self.last_composition
            );
        }

        fn wait_for_paint(&mut self, expected_doc: u64, expected_route: Route) {
            let mut committed = self.document == expected_doc;
            let mut painted = false;
            let mut loaded = false;
            // Draft autofocus can arrive after both the load and paint events.
            // Wait for this document's empty editor caret before sending IME input.
            let mut editor_ready = expected_route != Route::Draft;
            let deadline = Instant::now() + Duration::from_secs(12);
            while !(committed && painted && loaded && editor_ready) {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for ready doc={expected_doc} (committed={committed}, painted={painted}, loaded={loaded}, editor_ready={editor_ready})"
                );
                let Some(event) = self.next_event() else {
                    continue;
                };
                match event.kind {
                    Update::Committed(r)
                        if event.document == expected_doc && r == expected_route =>
                    {
                        committed = true;
                    }
                    Update::Paint { .. } if event.document == expected_doc => {
                        painted = true;
                    }
                    Update::Loading { busy: false, .. } if event.document == expected_doc => {
                        loaded = true;
                    }
                    Update::Selection(s)
                        if event.document == expected_doc
                            && s.range == Some(Utf16Range::collapsed(0)) =>
                    {
                        editor_ready = true;
                    }
                    Update::Failed(reason) => panic!("unexpected load failure: {reason}"),
                    Update::RendererExited(code) => panic!("renderer exited unexpectedly: {code}"),
                    _ => {}
                }
            }
        }

        fn read_focused_field_selection(&mut self, expected_text: &str) -> SelectionSnapshot {
            let doc = self.document;
            self.send_input(Input::Edit(EditCommand::SelectAll));
            let target = (!expected_text.is_empty()).then(|| expected_text.to_owned());
            let event = self.wait_until(Duration::from_secs(6), |e| {
                matches!(
                    &e.kind,
                    Update::Selection(s) if e.document == doc && s.selected_text == target
                )
            });
            match event.kind {
                Update::Selection(s) => s,
                _ => unreachable!(),
            }
        }
    }

    impl Drop for HeadlessHelper {
        fn drop(&mut self) {
            let _ = self.socket.shutdown(Shutdown::Both);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = self.child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn set_composition(text: &str) -> Input {
        let len = utf16_len(text);
        Input::Ime(ImeCommand::SetComposition {
            text: text.into(),
            underlines: vec![ImeUnderline {
                range: Utf16Range::new(0, len),
                thick: false,
                style: UnderlineStyle::Solid,
            }],
            replacement_range: None,
            selection_range: Some(Utf16Range::collapsed(len)),
        })
    }

    fn commit_text(text: &str) -> Input {
        Input::Ime(ImeCommand::CommitText {
            text: text.into(),
            replacement_range: None,
            relative_cursor_pos: 0,
        })
    }

    fn send_raw_key(
        helper: &HeadlessHelper,
        key: &str,
        text: &str,
        emit_char: bool,
        modifiers: u32,
    ) {
        helper.send_input(Input::Key(KeyInput {
            down: true,
            repeat: (modifiers & event_flags::IS_REPEAT) != 0,
            key: key.into(),
            text: text.into(),
            modifiers,
            emit_char,
            native_key_code: 0,
        }));
        helper.send_input(Input::Key(KeyInput {
            down: false,
            repeat: false,
            key: key.into(),
            text: String::new(),
            modifiers: modifiers & !event_flags::IS_REPEAT,
            emit_char: false,
            native_key_code: 0,
        }));
    }

    #[test]
    fn cef_ime_compose_cancel_commit_unicode_and_bounds_on_draft() {
        let mut helper = HeadlessHelper::start(Route::Draft);

        // 1. Preedit Japanese text and verify CEF reports real composition range & character bounds.
        let doc = helper.document;
        helper.send_input(set_composition("にほんご"));
        let comp = helper.wait_until(Duration::from_secs(6), |e| {
            matches!(
                &e.kind,
                Update::CompositionRange(c)
                    if e.document == doc && !c.character_bounds.is_empty()
            )
        });
        let Update::CompositionRange(bounds) = comp.kind else {
            unreachable!()
        };
        assert_eq!(bounds.range, Utf16Range::new(0, 4));
        assert_eq!(bounds.character_bounds.len(), 4);
        assert!(bounds.character_bounds[0].width > 0 && bounds.character_bounds[0].height > 0);

        // 2. Cancel composition cleanly and verify preedit is discarded.
        helper.send_input(Input::Ime(ImeCommand::CancelComposition));

        // 3. Compose again and commit Japanese text once (no doubling).
        helper.send_input(set_composition("にほんご"));
        helper.send_input(commit_text("日本語"));

        // 4. Dead key ("´" -> "é"), AltGr ("€"), repeat ("!"), second layout ("д"), emoji ("🦀").
        helper.send_input(set_composition("´"));
        send_raw_key(&helper, "dead_acute", "", false, 0);
        send_raw_key(&helper, "eacute", "", false, 0);
        helper.send_input(commit_text("é"));

        send_raw_key(&helper, "EuroSign", "", false, 0);
        helper.send_input(commit_text("€"));

        send_raw_key(&helper, "!", "", false, event_flags::IS_REPEAT);
        helper.send_input(commit_text("!"));

        send_raw_key(&helper, "l", "", false, 0);
        helper.send_input(commit_text("д"));

        helper.send_input(commit_text("🦀"));

        // 5. Finish active composition via ImeFinishComposingText.
        helper.send_input(set_composition("かな"));
        helper.send_input(Input::Ime(ImeCommand::FinishComposition {
            keep_selection: false,
        }));

        // 6. Ctrl+Space does not insert a stray space into the input.
        send_raw_key(&helper, "space", "", false, event_flags::CONTROL_DOWN);

        // Verify exact DOM text and UTF-16 range (3 + 1 + 1 + 1 + 1 + 2 + 2 = 11 UTF-16 units).
        let expected = "日本語é€!д🦀かな";
        let selection = helper.read_focused_field_selection(expected);
        assert_eq!(selection.selected_text.as_deref(), Some(expected));
        assert_eq!(
            selection.range,
            Some(Utf16Range::new(0, utf16_len(expected)))
        );
        assert_eq!(utf16_len(expected), 11);

        // 7. Explicit UTF-16 replacement_range replacing the 2-unit emoji surrogate pair (7..9).
        helper.send_input(Input::Ime(ImeCommand::CommitText {
            text: "🎉".into(),
            replacement_range: Some(Utf16Range::new(7, 9)),
            relative_cursor_pos: 0,
        }));
        let replaced = "日本語é€!д🎉かな";
        let selection_after = helper.read_focused_field_selection(replaced);
        assert_eq!(selection_after.selected_text.as_deref(), Some(replaced));
        assert_eq!(
            selection_after.range,
            Some(Utf16Range::new(0, utf16_len(replaced)))
        );
    }

    #[test]
    fn cef_clipboard_copy_cut_paste_selection_replacement_and_drag_on_draft() {
        let mut helper = HeadlessHelper::start(Route::Draft);

        // Commit text, select all, and copy -> helper reports Update::ClipboardText.
        helper.send_input(commit_text("Hello world"));
        let _ = helper.read_focused_field_selection("Hello world");
        helper.send_input(Input::Edit(EditCommand::Copy));
        let copied = helper.wait_until(
            Duration::from_secs(6),
            |e| matches!(&e.kind, Update::ClipboardText(t) if t == "Hello world"),
        );
        assert!(matches!(copied.kind, Update::ClipboardText(ref t) if t == "Hello world"));

        // Replace current selection with plain-text paste.
        helper.send_input(Input::Edit(EditCommand::Paste {
            text: "Scheldt".into(),
            plain_text: true,
        }));
        let replaced = helper.read_focused_field_selection("Scheldt");
        assert_eq!(replaced.selected_text.as_deref(), Some("Scheldt"));

        // Cut selection -> emits ClipboardText and empties the input.
        helper.send_input(Input::Edit(EditCommand::Cut));
        let cut = helper.wait_until(
            Duration::from_secs(6),
            |e| matches!(&e.kind, Update::ClipboardText(t) if t == "Scheldt"),
        );
        assert!(matches!(cut.kind, Update::ClipboardText(ref t) if t == "Scheldt"));

        // Paste back and submit heading via Enter (RAWKEYDOWN + CHAR '\r').
        helper.send_input(Input::Edit(EditCommand::Paste {
            text: "Ferry note".into(),
            plain_text: true,
        }));
        let _ = helper.read_focused_field_selection("Ferry note");

        // Tab to Note textarea and verify multi-line plain-text paste.
        send_raw_key(&helper, "tab", "", false, 0);
        helper.send_input(Input::Edit(EditCommand::Paste {
            text: "Line 1\nLine 2".into(),
            plain_text: true,
        }));
        let multiline = helper.read_focused_field_selection("Line 1\nLine 2");
        assert_eq!(multiline.selected_text.as_deref(), Some("Line 1\nLine 2"));

        // Exercise plain-text drag-and-drop enter/over/leave cleanly.
        helper.send_input(Input::Drag(TextDrag::Enter {
            x: 200,
            y: 300,
            modifiers: event_flags::LEFT_MOUSE_BUTTON,
            text: "dragged".into(),
        }));
        helper.send_input(Input::Drag(TextDrag::Over {
            x: 210,
            y: 305,
            modifiers: event_flags::LEFT_MOUSE_BUTTON,
        }));
        helper.send_input(Input::Drag(TextDrag::Leave));

        // Tab to submit button and press Enter -> document.title updates.
        send_raw_key(&helper, "tab", "", false, 0);
        send_raw_key(&helper, "enter", "\r", true, 0);
        let _ = helper.wait_until(
            Duration::from_secs(6),
            |e| matches!(&e.kind, Update::Title(t) if t.contains("Note kept")),
        );
    }

    #[test]
    fn cef_document_change_rejects_stale_input_and_resets_ime() {
        let mut helper = HeadlessHelper::start(Route::Draft);
        assert_eq!(helper.document, 1);

        // Begin composition on document 1.
        helper.send_input(set_composition("みかん"));
        let _ = helper.wait_until(
            Duration::from_secs(6),
            |e| matches!(&e.kind, Update::CompositionRange(_) if e.document == 1),
        );

        // Navigate away to Journal (doc 2) and back to Draft (doc 3).
        helper.send_cmd(Control::Navigate(Route::Journal));
        helper.wait_for_paint(2, Route::Journal);
        helper.send_cmd(Control::Navigate(Route::Draft));
        helper.wait_for_paint(3, Route::Draft);

        // Send stale input tagged with document 1 — helper MUST drop it.
        helper.send_cmd(Control::Input {
            document: 1,
            layout_revision: 1,
            input: commit_text("STALE"),
        });
        helper.send_input(commit_text("Fresh"));

        let selection = helper.read_focused_field_selection("Fresh");
        assert_eq!(selection.selected_text.as_deref(), Some("Fresh"));
        assert_eq!(selection.range, Some(Utf16Range::new(0, 5)));
    }
}
