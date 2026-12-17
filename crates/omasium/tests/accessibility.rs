//! Isolated accessibility and recovery tests for Phase 2.7.
//!
//! Runs strictly against the compiled local fixtures (`omasium://journal/` and
//! `omasium://draft/`) with disposable temporary homes/profiles and no user
//! desktop bus, compositor, or network access.

use omasium::accessibility::{
    A11yActionStatus, A11yDocumentState, A11yLocationChange, A11yNodeData, A11yNodeKey, A11yRect,
    A11yRole, A11yTreeDelta, PageGeometry,
};

#[test]
fn simulated_device_loss_and_scale_change_preserve_clean_accessibility_recovery() {
    // Phase 2.4 GPU surface loss is not yet wired on this branch; simulate the
    // backend loss/recovery contract on the shared state and geometry layer.
    let mut state = A11yDocumentState::new();
    state.reset_for_document(1);

    let make = |id, role, name: &str, y: f32, children| A11yNodeData {
        id,
        role,
        name: Some(name.into()),
        value: None,
        description: None,
        placeholder: None,
        url: None,
        html_tag: None,
        dom_node_id: Some(100 + id),
        child_ids: children,
        child_tree_id: None,
        offset_container_id: if id == 1 { None } else { Some(1) },
        bounds: A11yRect::new(16.0, y, 220.0, 32.0),
        transform: None,
        scroll_x: 0.0,
        scroll_y: 0.0,
        focusable: id == 2,
        editable: id == 2,
        multiline: false,
        disabled: false,
        required: false,
        offscreen: false,
        ignored: false,
        checked: None,
        heading_level: None,
        live: None,
    };

    let delta = A11yTreeDelta {
        tree_id: "main".into(),
        parent_tree_id: None,
        focused_tree_id: Some("main".into()),
        root_id: Some(1),
        focus_id: Some(2),
        node_id_to_clear: None,
        has_tree_data: true,
        title: Some("Write a note".into()),
        url: Some("omasium://draft/".into()),
        nodes: vec![
            make(1, A11yRole::RootWebArea, "Write a note", 0.0, vec![2]),
            make(2, A11yRole::TextField, "Heading", 60.0, vec![]),
        ],
    };
    assert!(state.apply_tree_delta(1, delta.clone()));

    let key_before_loss = A11yNodeKey::new(1, "main", 2);
    assert!(state.validate_action(&key_before_loss).is_ok());

    // Scale transition 1x -> 2x updates physical bounds via measured geometry.
    let g1 = PageGeometry {
        origin_x: 0.0,
        origin_y: 42.0,
        width: 800.0,
        height: 558.0,
        scale: 1.0,
        revision: 1,
    };
    let g2 = PageGeometry {
        scale: 2.0,
        revision: 2,
        ..g1
    };
    let logical = state.resolve_bounds("main", 2);
    assert_eq!(logical.to_window_physical(g1), [32.0, 102.0, 252.0, 134.0]);
    assert_eq!(logical.to_window_physical(g2), [64.0, 204.0, 504.0, 268.0]);

    // Location update moves node cleanly without rebuilding the whole tree.
    assert!(state.apply_location_changes(
        1,
        &[A11yLocationChange {
            tree_id: "main".into(),
            node_id: 2,
            offset_container_id: Some(1),
            bounds: A11yRect::new(16.0, 120.0, 220.0, 32.0),
            transform: None,
        }]
    ));
    assert_eq!(state.resolve_bounds("main", 2).y, 120.0);

    // Simulated device loss clears all live accessible nodes.
    state.clear();
    assert!(state.is_empty());
    assert_eq!(
        state.validate_action(&key_before_loss),
        Err(A11yActionStatus::StaleDocument { active_document: 0 })
    );

    // Recovery commits a fresh document and restores clean node identity.
    state.reset_for_document(2);
    assert!(state.apply_tree_delta(2, delta));
    assert_eq!(
        state.validate_action(&key_before_loss),
        Err(A11yActionStatus::StaleDocument { active_document: 2 })
    );
    assert!(
        state
            .validate_action(&A11yNodeKey::new(2, "main", 2))
            .is_ok()
    );
}

#[cfg(feature = "cef")]
mod cef_live {
    use super::*;
    use omasium::accessibility::A11yAction;
    use omasium::{Control, Event, PageLayout, Route, Update, pixel_bytes, receive, send};
    use std::fs;
    use std::io::{self, BufReader, Read};
    use std::net::Shutdown;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    const HELPER: &str = env!("CARGO_BIN_EXE_omasium-cef");

    struct LiveHarness {
        socket: UnixStream,
        child: Child,
        _home: tempfile::TempDir,
        rx: mpsc::Receiver<io::Result<Event>>,
        document: u64,
        route: Option<Route>,
        title: String,
        a11y: A11yDocumentState,
        location_updates: usize,
        outcomes: Vec<omasium::accessibility::A11yActionOutcome>,
        renderer_exits: Vec<i32>,
    }

    impl LiveHarness {
        fn start(route: Route, layout: PageLayout) -> Self {
            let home = tempfile::Builder::new()
                .prefix("omasium-a11y-")
                .tempdir_in("/tmp")
                .unwrap();
            let root = home.path();
            let (socket, peer) = UnixStream::pair().unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            send(&socket, &(route, layout)).unwrap();

            let child = Command::new(HELPER)
                .env("HOME", root)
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
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();

            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                loop {
                    let msg = read_event(&mut reader);
                    let err = msg.is_err();
                    if tx.send(msg).is_err() || err {
                        break;
                    }
                }
            });

            Self {
                socket,
                child,
                _home: home,
                rx,
                document: 0,
                route: None,
                title: String::new(),
                a11y: A11yDocumentState::new(),
                location_updates: 0,
                outcomes: Vec::new(),
                renderer_exits: Vec::new(),
            }
        }

        fn send(&self, cmd: &Control) {
            send(&self.socket, cmd).unwrap();
        }

        fn pump_until(
            &mut self,
            label: &str,
            timeout: Duration,
            mut pred: impl FnMut(&Self) -> bool,
        ) {
            let deadline = Instant::now() + timeout;
            while !pred(self) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let nodes: Vec<_> = self
                        .a11y
                        .iter_nodes()
                        .into_iter()
                        .map(|(k, n)| {
                            format!(
                                "({}, {:?}, name={:?}, bounds={:?}, cid={:?}, scroll=({},{}), xform={})",
                                k.node_id, n.role, n.name, n.bounds, n.offset_container_id, n.scroll_x, n.scroll_y, n.transform.is_some()
                            )
                        })
                        .collect();
                    panic!(
                        "timed out waiting for '{label}' (doc={}, title={:?}, focused={:?}, loc_updates={}, outcomes={:?})\nnodes:\n{}",
                        self.document,
                        self.title,
                        self.a11y.focused_node_key(),
                        self.location_updates,
                        self.outcomes,
                        nodes.join("\n")
                    );
                }
                match self
                    .rx
                    .recv_timeout(remaining.min(Duration::from_millis(200)))
                {
                    Ok(Ok(event)) => self.apply(event),
                    Ok(Err(e)) => panic!("helper socket closed unexpectedly during '{label}': {e}"),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        panic!("helper reader disconnected during '{label}'")
                    }
                }
            }
        }

        fn apply(&mut self, event: Event) {
            if event.document < self.document
                && !matches!(
                    event.kind,
                    Update::A11yActionResult(_) | Update::RendererExited(_)
                )
            {
                return;
            }
            match event.kind {
                Update::Committed(route) => {
                    self.document = event.document;
                    self.route = Some(route);
                    self.title.clear();
                    self.a11y.reset_for_document(event.document);
                }
                Update::Title(title) => {
                    if event.document == self.document {
                        self.title = title;
                    }
                }
                Update::A11yTree(delta) => {
                    self.a11y.apply_tree_delta(event.document, delta);
                }
                Update::A11yLocations(changes) => {
                    if self.a11y.apply_location_changes(event.document, &changes) {
                        self.location_updates += 1;
                    }
                }
                Update::A11yActionResult(outcome) => {
                    self.outcomes.push(outcome);
                }
                Update::RendererExited(code) => {
                    self.a11y.clear();
                    self.renderer_exits.push(code);
                }
                Update::Address(_)
                | Update::Loading { .. }
                | Update::Paint { .. }
                | Update::Failed(_)
                | Update::Cursor(_)
                | Update::Fullscreen(_)
                | Update::PopupShow { .. }
                | Update::PopupRect { .. }
                | Update::PopupPaint { .. }
                | Update::Selection(_)
                | Update::CompositionRange(_)
                | Update::TextInputState(_)
                | Update::ClipboardText(_) => {}
            }
        }

        fn find_node(
            &self,
            role: A11yRole,
            name_contains: &str,
        ) -> Option<(A11yNodeKey, A11yNodeData)> {
            self.a11y
                .iter_nodes()
                .into_iter()
                .find(|(_, node)| {
                    node.role == role
                        && node
                            .name
                            .as_deref()
                            .is_some_and(|n| n.contains(name_contains))
                })
                .map(|(k, n)| (k, n.clone()))
        }

        fn find_nodes(
            &self,
            role: A11yRole,
            name_contains: &str,
        ) -> Vec<(A11yNodeKey, A11yNodeData)> {
            self.a11y
                .iter_nodes()
                .into_iter()
                .filter(|(_, node)| {
                    node.role == role
                        && node
                            .name
                            .as_deref()
                            .is_some_and(|n| n.contains(name_contains))
                })
                .map(|(k, n)| (k, n.clone()))
                .collect()
        }

        fn tree_contains_text(&self, needle: &str) -> bool {
            self.a11y.iter_nodes().into_iter().any(|(_, node)| {
                node.name.as_deref().is_some_and(|s| s.contains(needle))
                    || node.value.as_deref().is_some_and(|s| s.contains(needle))
            })
        }

        fn shutdown_cleanly(mut self) -> String {
            let _ = self.socket.shutdown(Shutdown::Both);
            let deadline = Instant::now() + Duration::from_secs(6);
            loop {
                match self.child.try_wait().unwrap() {
                    Some(status) => {
                        let mut stdout = String::new();
                        if let Some(mut out) = self.child.stdout.take() {
                            let _ = out.read_to_string(&mut stdout);
                        }
                        let mut stderr = String::new();
                        if let Some(mut err) = self.child.stderr.take() {
                            let _ = err.read_to_string(&mut stderr);
                        }
                        assert!(
                            status.success(),
                            "helper exited with {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
                        );
                        return stdout;
                    }
                    None if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                    None => {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        panic!("helper did not shut down cleanly in time");
                    }
                }
            }
        }
    }

    fn read_event(input: &mut impl Read) -> io::Result<Event> {
        let event: Event = receive(&mut *input)?;
        if let Update::Paint { width, height, .. } | Update::PopupPaint { width, height, .. } =
            event.kind
        {
            let mut pixels = vec![0u8; pixel_bytes(width, height)?];
            input.read_exact(&mut pixels)?;
        }
        Ok(event)
    }

    fn descendants(pid: u32) -> Vec<u32> {
        let mut found = Vec::new();
        let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) else {
            return found;
        };
        for entry in entries.flatten() {
            let Ok(text) = fs::read_to_string(entry.path().join("children")) else {
                continue;
            };
            for tok in text.split_ascii_whitespace() {
                if let Ok(child) = tok.parse::<u32>() {
                    found.push(child);
                    found.extend(descendants(child));
                }
            }
        }
        found
    }

    fn find_renderer_pids(helper_pid: u32) -> Vec<(u32, u64)> {
        let mut renderers = Vec::new();
        for pid in descendants(helper_pid) {
            let proc = Path::new("/proc").join(pid.to_string());
            let Ok(comm) = fs::read_to_string(proc.join("comm")) else {
                continue;
            };
            if comm.trim() != "omasium-cef" {
                continue;
            }
            let Ok(tasks) = fs::read_dir(proc.join("task")) else {
                continue;
            };
            let has_compositor = tasks.flatten().any(|t| {
                fs::read_to_string(t.path().join("comm"))
                    .map(|c| c.trim() == "Compositor")
                    .unwrap_or(false)
            });
            if !has_compositor {
                continue;
            }
            let rss = fs::read_to_string(proc.join("status"))
                .ok()
                .and_then(|s| {
                    s.lines().find_map(|line| {
                        line.strip_prefix("VmRSS:")
                            .and_then(|v| v.split_ascii_whitespace().next())
                            .and_then(|n| n.parse::<u64>().ok())
                    })
                })
                .unwrap_or(0);
            renderers.push((pid, rss));
        }
        renderers
    }

    #[test]
    fn cef_accessibility_tree_bounds_reverse_form_interaction_and_stale_rejection() {
        // Use a short 220px viewport so the Note textarea and submit button on
        // draft.html, and the footer link on journal.html, are genuinely offscreen.
        let layout = PageLayout::from_view(1, 800, 220, 1.0);
        let mut harness = LiveHarness::start(Route::Draft, layout);
        harness.send(&Control::SetAccessibility(true));

        // 1. Wait for draft.html commit and live CEF AX tree containing heading,
        //    link, editable controls and submit button.
        harness.pump_until("draft initial tree", Duration::from_secs(12), |h| {
            h.document == 1
                && h.find_node(A11yRole::Heading, "Write a note").is_some()
                && h.find_node(A11yRole::Link, "Back to journal").is_some()
                && h.find_node(A11yRole::TextField, "Heading").is_some()
                && h.find_node(A11yRole::MultilineTextField, "Note").is_some()
                && h.find_node(A11yRole::Button, "Keep on this page").is_some()
        });

        let (heading_key, _) = harness
            .find_node(A11yRole::Heading, "Write a note")
            .unwrap();
        let (back_link_key, _) = harness
            .find_node(A11yRole::Link, "Back to journal")
            .unwrap();
        let (title_input_key, _) = harness.find_node(A11yRole::TextField, "Heading").unwrap();
        let (note_input_key, _) = harness
            .find_node(A11yRole::MultilineTextField, "Note")
            .unwrap();
        let (submit_key, _) = harness
            .find_node(A11yRole::Button, "Keep on this page")
            .unwrap();

        // Verify resolved bounds are populated and the submit button is truly offscreen.
        let heading_bounds = harness
            .a11y
            .resolve_bounds(&heading_key.tree_id, heading_key.node_id);
        let submit_bounds = harness
            .a11y
            .resolve_bounds(&submit_key.tree_id, submit_key.node_id);
        assert!(
            heading_bounds.width > 10.0 && heading_bounds.height > 10.0,
            "heading bounds missing: {heading_bounds:?}"
        );
        assert!(
            submit_bounds.y >= layout.logical_height as f32,
            "expected submit button offscreen below {}px, got {submit_bounds:?}",
            layout.logical_height
        );

        // 2. Reverse SetValue on the real Heading input and verify live DOM & AX updates.
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 1,
                target: title_input_key.clone(),
                action: A11yAction::SetValue("Schellebelle ferry".into()),
            },
        ));
        harness.pump_until("SetValue applied on Heading", Duration::from_secs(8), |h| {
            h.outcomes
                .iter()
                .any(|o| o.request_id == 1 && o.status == A11yActionStatus::Applied)
                && h.a11y
                    .get(&title_input_key)
                    .and_then(|n| n.value.as_deref())
                    == Some("Schellebelle ferry")
                && h.tree_contains_text("Editing · Only on this page")
        });

        // 3. Reverse Focus on the offscreen Note textarea and verify CEF AX focus moves.
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 2,
                target: note_input_key.clone(),
                action: A11yAction::Focus,
            },
        ));
        harness.pump_until("Focus applied on Note", Duration::from_secs(8), |h| {
            h.outcomes
                .iter()
                .any(|o| o.request_id == 2 && o.status == A11yActionStatus::Applied)
                && h.a11y.focused_node_key().as_ref() == Some(&note_input_key)
        });

        // 4. Reverse Activate on the offscreen submit button (no guessed coordinates)
        //    and verify actual DOM submission state: document.title + <output> text.
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 3,
                target: submit_key.clone(),
                action: A11yAction::Activate,
            },
        ));
        harness.pump_until(
            "Activate applied on submit button",
            Duration::from_secs(8),
            |h| {
                h.outcomes
                    .iter()
                    .any(|o| o.request_id == 3 && o.status == A11yActionStatus::Applied)
                    && h.title == "Note kept · Low Tide"
                    && h.tree_contains_text("Kept here · Schellebelle ferry")
            },
        );

        // 5. Explicit unsupported action report (SetValue on a non-editable heading).
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 4,
                target: heading_key.clone(),
                action: A11yAction::SetValue("cannot edit heading".into()),
            },
        ));
        harness.pump_until(
            "Unsupported SetValue on heading",
            Duration::from_secs(5),
            |h| {
                h.outcomes.iter().any(|o| {
                    o.request_id == 4 && matches!(o.status, A11yActionStatus::Unsupported(_))
                })
            },
        );

        // 6. Stale node rejection (non-existent node ID in active document/tree).
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 5,
                target: A11yNodeKey::new(1, &heading_key.tree_id, 999_999),
                action: A11yAction::Focus,
            },
        ));
        harness.pump_until("StaleNode rejection", Duration::from_secs(5), |h| {
            h.outcomes
                .iter()
                .any(|o| o.request_id == 5 && o.status == A11yActionStatus::StaleNode)
        });

        // 7. Activate the link to navigate to journal.html (document 2) and verify
        //    document invalidation rejects stale actions from document 1.
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 6,
                target: back_link_key,
                action: A11yAction::Activate,
            },
        ));
        harness.pump_until("navigate to journal doc 2", Duration::from_secs(12), |h| {
            h.document == 2
                && h.route == Some(Route::Journal)
                && h.find_node(A11yRole::Heading, "Following the Scheldt")
                    .is_some()
                && h.find_nodes(A11yRole::Link, "Write a note").len() >= 2
        });

        // Replay action against document 1's submit button -> must be rejected as StaleDocument.
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 7,
                target: submit_key,
                action: A11yAction::Activate,
            },
        ));
        harness.pump_until("StaleDocument rejection", Duration::from_secs(5), |h| {
            h.outcomes.iter().any(|o| {
                o.request_id == 7
                    && o.status == A11yActionStatus::StaleDocument { active_document: 2 }
            })
        });

        // 8. Verify live CEF bounds update on resize, plus ScrollIntoView and
        //    Activate on the OFFSCREEN footer link on journal.html (which has
        //    strict CSP with NO script-src) navigating to document 3 (draft.html).
        let links = harness.find_nodes(A11yRole::Link, "Write a note");
        let (footer_link_key, footer_before) = links
            .into_iter()
            .map(|(k, _)| {
                let rect = harness.a11y.resolve_bounds(&k.tree_id, k.node_id);
                (k, rect)
            })
            .max_by(|a, b| a.1.y.total_cmp(&b.1.y))
            .unwrap();
        assert!(
            footer_before.y > layout.logical_height as f32,
            "expected footer link offscreen below {}px, got {footer_before:?}",
            layout.logical_height
        );

        harness.send(&Control::Resize(PageLayout::from_view(2, 520, 220, 1.0)));
        harness.pump_until(
            "live bounds update after resize",
            Duration::from_secs(6),
            |h| {
                let after = h
                    .a11y
                    .resolve_bounds(&footer_link_key.tree_id, footer_link_key.node_id);
                (after.x - footer_before.x).abs() > 20.0
            },
        );

        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 8,
                target: footer_link_key.clone(),
                action: A11yAction::ScrollIntoView,
            },
        ));
        harness.pump_until(
            "ScrollIntoView on offscreen footer link",
            Duration::from_secs(6),
            |h| {
                h.outcomes
                    .iter()
                    .any(|o| o.request_id == 8 && o.status == A11yActionStatus::Applied)
            },
        );

        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 9,
                target: footer_link_key,
                action: A11yAction::Activate,
            },
        ));
        harness.pump_until(
            "offscreen footer link nav to draft doc 3",
            Duration::from_secs(12),
            |h| {
                h.document == 3
                    && h.route == Some(Route::Draft)
                    && h.find_node(A11yRole::Heading, "Write a note").is_some()
            },
        );

        let stdout = harness.shutdown_cleanly();
        assert!(stdout.contains("CEF shut down cleanly"), "{stdout}");
    }

    #[test]
    fn cef_renderer_exit_and_helper_disconnect_invalidate_tree_and_recover() {
        let layout = PageLayout::from_view(1, 800, 600, 1.0);
        let mut harness = LiveHarness::start(Route::Journal, layout);
        harness.send(&Control::SetAccessibility(true));

        harness.pump_until("journal initial tree", Duration::from_secs(12), |h| {
            h.document == 1
                && h.find_node(A11yRole::Heading, "Following the Scheldt")
                    .is_some()
        });

        let (stale_link_key, _) = harness.find_node(A11yRole::Link, "Write a note").unwrap();

        // Terminate the active Chromium renderer (highest RSS Compositor child).
        let renderers = find_renderer_pids(harness.child.id());
        assert!(
            !renderers.is_empty(),
            "expected a Chromium renderer process"
        );
        let (victim_pid, _) = *renderers.iter().max_by_key(|(_, rss)| *rss).unwrap();
        let kill_status = Command::new("kill")
            .args(["-9", &victim_pid.to_string()])
            .status()
            .unwrap();
        assert!(kill_status.success());

        harness.pump_until("renderer exit event", Duration::from_secs(8), |h| {
            !h.renderer_exits.is_empty()
        });
        assert!(
            harness.a11y.is_empty(),
            "stale accessible nodes must be cleared on renderer exit"
        );

        // Stale action sent right after renderer exit must be rejected.
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 1,
                target: stale_link_key.clone(),
                action: A11yAction::Activate,
            },
        ));
        harness.pump_until(
            "stale action after renderer exit",
            Duration::from_secs(5),
            |h| {
                h.outcomes.iter().any(|o| {
                    o.request_id == 1
                        && matches!(
                            o.status,
                            A11yActionStatus::StaleDocument { .. } | A11yActionStatus::StaleNode
                        )
                })
            },
        );

        // Reload recovers cleanly into document 2 with a fresh AX tree.
        harness.send(&Control::Reload);
        harness.pump_until("reload recovery doc 2", Duration::from_secs(12), |h| {
            h.document == 2
                && h.find_node(A11yRole::Heading, "Following the Scheldt")
                    .is_some()
        });

        // Old document 1 key remains rejected after recovery.
        harness.send(&Control::A11yAction(
            omasium::accessibility::A11yActionRequest {
                request_id: 2,
                target: stale_link_key,
                action: A11yAction::Activate,
            },
        ));
        harness.pump_until("stale doc 1 after reload", Duration::from_secs(5), |h| {
            h.outcomes.iter().any(|o| {
                o.request_id == 2
                    && o.status == A11yActionStatus::StaleDocument { active_document: 2 }
            })
        });

        // Simulate abrupt helper disconnect (kill helper process directly).
        harness.child.kill().unwrap();
        let _ = harness.child.wait();
        let eof_deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_disconnect = false;
        while Instant::now() < eof_deadline {
            match harness.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    saw_disconnect = true;
                    break;
                }
                Ok(Ok(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        assert!(
            saw_disconnect,
            "expected socket EOF after helper disconnect"
        );
        harness.a11y.clear();
        assert!(harness.a11y.is_empty());

        // Replacement helper starts cleanly and exposes a fresh accessible tree.
        let mut recovered = LiveHarness::start(Route::Draft, layout);
        recovered.send(&Control::SetAccessibility(true));
        recovered.pump_until("recovered helper tree", Duration::from_secs(12), |h| {
            h.document == 1
                && h.find_node(A11yRole::Heading, "Write a note").is_some()
                && h.find_node(A11yRole::TextField, "Heading").is_some()
        });
        let stdout = recovered.shutdown_cleanly();
        assert!(stdout.contains("CEF shut down cleanly"), "{stdout}");
    }
}
