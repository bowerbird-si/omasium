//! Live moves preserve the browser's ViewId, document and profile.
use super::*;
use omasium_core::{SplitOptions, WindowId};
use omasium_protocol::{ActionResponse, ActionStatus};
use serde_json::Value;
use serde_json::json;

use omasium_core::{FolderId, SplitPair};
use shell::cef_engine::RailDropTarget;

#[derive(Clone, Copy)]
pub(super) struct ReturnSlot {
    tab: TabId,
    window: WindowId,
    folder: Option<FolderId>,
    index: usize,
    split: Option<SplitPair>,
}

#[derive(Default)]
struct LastMove(Option<(ReturnSlot, WindowId, bool)>);
impl gpui::Global for LastMove {}

#[derive(Clone, Copy)]
enum Placement {
    Drop(RailDropTarget),
    Undo(ReturnSlot),
}

impl Shell {
    pub(super) fn return_slot(&self, tab: TabId) -> Option<ReturnSlot> {
        let t = self.controller.tab(tab)?;
        if self.window_mode != WindowMode::Browser
            || t.is_private
            || t.pin_id.is_some()
            || t.global_pin_id.is_some()
        {
            return None;
        }
        let window = self.controller.window_id();
        Some(ReturnSlot {
            tab,
            window,
            folder: t.folder_id,
            index: self.controller.state().window(window)?.tab_index(tab)?,
            split: t
                .split_pair_id
                .and_then(|id| self.controller.split_pair(id).copied()),
        })
    }

    pub(super) fn remember_local(&self, slot: Option<ReturnSlot>, cx: &mut Context<Self>) {
        if let Some(slot) = slot
            && self
                .return_slot(slot.tab)
                .is_some_and(|new| new.folder != slot.folder || new.index != slot.index)
        {
            cx.set_global(LastMove(Some((slot, slot.window, false))));
        }
    }

    fn restore_slot(&mut self, slot: ReturnSlot, window: &mut Window, cx: &mut Context<Self>) {
        if slot.window != self.controller.window_id() {
            return;
        }
        if self
            .controller
            .tab(slot.tab)
            .is_some_and(|t| t.folder_id != slot.folder)
        {
            let _ = self.controller.move_tab_to_folder(slot.tab, slot.folder);
        }
        let _ = self.controller.reorder_tab(
            slot.tab,
            slot.index
                .min(self.controller.tab_count().saturating_sub(1)),
        );
        if let Some(pair) = slot.split
            && let Ok(fx) = self.controller.restore_pair(pair)
        {
            self.apply_engine_effects(fx, window, cx);
            self.sync_active_native_page(window, cx);
        }
        self.controller.save_session_snapshot();
        cx.notify();
    }

    pub(super) fn undo_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((slot, to, closed)) = cx.try_global::<LastMove>().and_then(|last| last.0) else {
            self.show_toast("No recent tab move to undo.", window, cx);
            return;
        };
        if self.is_private_step_active() || self.controller.is_private_workspace_active() {
            return;
        }
        // Release the command palette's borrow before updating either window.
        let caller = cx.entity().downgrade();
        cx.defer(move |cx| {
            let target = find_browser(to, cx);
            let restored = target
                .and_then(|(h, shell)| {
                    h.update(cx, |_, win, cx| {
                        shell.update(cx, |this, cx| {
                            if this.is_private_step_active() || this.return_slot(slot.tab).is_none()
                            {
                                return false;
                            }
                            if closed {
                                if this.controller.tab_count() <= 1 {
                                    return false;
                                }
                                this.detach_into(slot.tab, WindowMode::Browser, None, win, cx);
                            } else if slot.window == to {
                                this.restore_slot(slot, win, cx);
                            } else if !this.move_to_browser(
                                slot.tab,
                                Some(slot.window),
                                None,
                                Some(Placement::Undo(slot)),
                                win,
                                cx,
                            ) {
                                return false;
                            }
                            true
                        })
                    })
                    .ok()
                })
                .unwrap_or(false);
            if restored {
                cx.set_global(LastMove::default());
            } else {
                let _ = caller.update(cx, |this, cx| {
                    this.show_timed_hint(
                        "The original tab or workspace is unavailable.",
                        Duration::from_secs(5),
                        cx,
                    )
                });
            }
        });
    }

    pub(super) fn drop_between_windows(
        &self,
        tab: TabId,
        from: WindowId,
        to: WindowId,
        target: RailDropTarget,
        cx: &mut Context<Self>,
    ) {
        if from == to {
            return;
        }
        cx.defer(move |cx| {
            if let Some((h, source)) = find_browser(from, cx) {
                let _ = h.update(cx, |_, win, cx| {
                    source.update(cx, |this, cx| {
                        if this.return_slot(tab).is_none()
                            || !this.move_to_browser(
                                tab,
                                Some(to),
                                None,
                                Some(Placement::Drop(target)),
                                win,
                                cx,
                            )
                        {
                            this.show_toast(
                                "Move unavailable. Choose an ordinary tab and window.",
                                win,
                                cx,
                            );
                        }
                    })
                });
            }
        });
    }

    pub(super) fn drag_targets(&self, cx: &Context<Self>) -> Vec<(WindowId, String)> {
        if !cx.has_active_drag()
            || self.is_private_step_active()
            || self.controller.is_private_workspace_active()
        {
            return vec![];
        }
        let Some(reg) = cx.try_global::<OpenBrowserWindows>() else {
            return vec![];
        };
        reg.entries
            .iter()
            .enumerate()
            .filter_map(|(i, (_, weak))| {
                let other = weak.upgrade()?;
                if other == cx.entity() {
                    return None;
                }
                let dest = other.read(cx);
                if dest.window_mode != WindowMode::Browser
                    || dest.is_private_step_active()
                    || dest.controller.is_private_workspace_active()
                {
                    return None;
                }
                Some((
                    dest.controller.window_id(),
                    format!(
                        "Window {} · {}",
                        i + 1,
                        dest.controller.workspace_chip_label()
                    ),
                ))
            })
            .collect()
    }
}

fn find_browser(
    id: WindowId,
    cx: &App,
) -> Option<(gpui::WindowHandle<gpui_base::Root>, Entity<Shell>)> {
    cx.try_global::<OpenBrowserWindows>()?
        .entries
        .iter()
        .find_map(|(h, weak)| {
            let shell = weak.upgrade()?;
            let valid = shell.read(cx).controller.window_id() == id
                && shell.read(cx).window_mode == WindowMode::Browser;
            valid.then_some((*h, shell))
        })
}

type Payload = (DetachedTabTransfer, Option<DetachedSurfaceSnapshot>);

#[derive(Default)]
pub(super) struct Completion {
    pub undo: Option<ReturnSlot>,
    pub picker: Option<gpui::AnyWindowHandle>,
    pub app: Option<WebAppLaunch>,
    pub reply: Option<BrokerRequestEnvelope>,
    pub source: Option<(gpui::AnyWindowHandle, WeakEntity<Shell>)>,
}

fn fail(reply: Option<BrokerRequestEnvelope>, reason: &str) {
    if let Some(env) = reply {
        let _ = env.reply_tx.send(ActionResponse::err(
            &env.request,
            ActionStatus::Unsupported,
            "window_action_failed",
            reason,
        ));
    }
}

impl Completion {
    pub fn finish(
        self,
        handle: Option<gpui::WindowHandle<gpui_base::Root>>,
        payload: Option<Payload>,
        cx: &mut App,
    ) {
        let destination = handle.and_then(|h| {
            cx.try_global::<OpenBrowserWindows>()?
                .entries
                .iter()
                .find(|(candidate, _)| candidate.window_id() == h.window_id())?
                .1
                .upgrade()
        });
        let Some(destination) = destination.filter(|s| {
            payload
                .as_ref()
                .is_none_or(|(t, _)| s.read(cx).controller.tab(t.tab_id).is_some())
        }) else {
            if let Some((source, weak)) = self.source
                && let Some(payload) = payload
            {
                let _ = source.update(cx, |_, window, cx| {
                    let _ =
                        weak.update(cx, |shell, cx| shell.restore_transfer(&payload, window, cx));
                });
            }
            fail(self.reply, "Could not open or adopt the requested tab");
            return;
        };
        if let Some(slot) = self.undo {
            let to = destination.read(cx).controller.window_id();
            cx.set_global(LastMove(Some((slot, to, false))));
        }
        if let Some(picker) = self.picker {
            let _ = picker.update(cx, |_, win, _cx| win.remove_window());
        }
        if let Some(env) = self.reply {
            if let Some(fold) = env.request.args.get("fold_rail").and_then(Value::as_bool) {
                destination.update(cx, |shell, cx| {
                    shell.controller.set_rail_folded(fold);
                    cx.notify();
                });
            }
            let shell = destination.read(cx);
            let ctrl = &shell.controller;
            let _ = env.reply_tx.send(ActionResponse::ok(
                &env.request,
                json!({
                    "opened":true, "app_id":shell.app_launch.as_ref().map_or(shell.window_mode.app_id(), |app|app.id.as_str()),
                    "window_id":ctrl.window_id().to_string(),
                    "tab_id":ctrl.active_tab_id().map(|t|t.to_string()),
                    "view_id":ctrl.active_view_id().map(ViewId::raw),
                    "url":ctrl.active_tab().map(|t| &t.current_url),
                    "detached": payload.is_some(),
                    "rail_folded":ctrl.rail_folded(),
                }),
            ));
        }
    }
}

fn pane(value: &Value) -> Option<SplitPane> {
    match value.as_str()? {
        "primary" => Some(SplitPane::Primary),
        "secondary" => Some(SplitPane::Secondary),
        _ => None,
    }
}

fn split_options(args: &Value) -> Option<SplitOptions> {
    let mut options = SplitOptions::default();
    if let Some(axis) = args.get("axis") {
        options.axis = match axis.as_str()? {
            "horizontal" => SplitAxis::Horizontal,
            "vertical" => SplitAxis::Vertical,
            _ => return None,
        };
    }
    if let Some(ratio) = args.get("ratio") {
        options.ratio = omasium_core::clamp_split_ratio(ratio.as_f64()? as f32);
    }
    if let Some(focus) = args.get("focused") {
        options.focused = pane(focus)?;
    }
    Some(options)
}

impl Shell {
    fn broker_split(
        &mut self,
        action: &str,
        args: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Value> {
        let ctrl = &mut self.controller;
        let fx = match action {
            "tab.split" => ctrl
                .split_existing_tabs(
                    args["primary_tab_id"].as_str()?.parse().ok()?,
                    args["secondary_tab_id"].as_str()?.parse().ok()?,
                    split_options(args)?,
                )
                .ok()?,
            "tab.focus_pane" => ctrl.focus_split_pane(pane(&args["pane"])?).ok()?,
            "tab.unsplit" => ctrl.unsplit_active().ok()?,
            "tab.swap_panes" => {
                ctrl.swap_split_panes().ok()?;
                vec![]
            }
            "tab.flip_split" => {
                ctrl.flip_split_axis().ok()?;
                vec![]
            }
            "tab.split_ratio" => {
                ctrl.set_split_ratio(split_options(args)?.ratio).ok()?;
                vec![]
            }
            _ => return None,
        };
        self.apply_engine_effects(fx, window, cx);
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        let ctrl = &self.controller;
        let Some(info) = ctrl.active_split() else {
            return Some(json!({"window_id":ctrl.window_id().to_string(), "split":false}));
        };
        Some(json!({
            "window_id":ctrl.window_id().to_string(), "split":true,
            "pair_id": ctrl.tab(info.primary)?.split_pair_id?.to_string(),
            "primary_tab_id":info.primary.to_string(), "secondary_tab_id":info.secondary.to_string(),
            "focused":if info.focused == SplitPane::Primary {"primary"} else {"secondary"},
            "axis":if info.axis == SplitAxis::Vertical {"vertical"} else {"horizontal"}, "ratio":info.ratio,
        }))
    }

    fn broker_move(
        &mut self,
        req: &omasium_protocol::ActionRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Value> {
        // Moves require an explicit source tab. An invalid destination must not
        // fall through to a different window, even when focus has changed.
        let args = &req.args;
        let tab: TabId = req
            .target
            .tab_id
            .as_deref()
            .or_else(|| args["tab_id"].as_str())?
            .parse()
            .ok()?;
        if req.action.as_str() == "tab.reorder" {
            let index = usize::try_from(args["index"].as_u64()?).ok()?;
            let undo = self.return_slot(tab);
            self.controller.reorder_tab(tab, index).ok()?;
            self.remember_local(undo, cx);
            let id = self.controller.window_id();
            return Some(
                json!({"tab_id":tab.to_string(), "window_id":id.to_string(), "index":self.controller.state().window(id)?.tab_index(tab)}),
            );
        }
        let view = self.controller.tab(tab)?.view_id.map(ViewId::raw);
        if let Some(folder) = args.get("folder_id") {
            if req.action.as_str() != "tab.move" || args.get("window_id").is_some() {
                return None;
            }
            let folder = folder.as_str()?.parse().ok()?;
            let undo = self.return_slot(tab);
            self.controller.move_tab_to_folder(tab, Some(folder)).ok()?;
            self.remember_local(undo, cx);
            return Some(
                json!({"tab_id":tab.to_string(), "folder_id":folder.to_string(), "moved":true}),
            );
        }
        let destination: WindowId = args["window_id"].as_str()?.parse().ok()?;
        let split = match args.get("mode") {
            None => None,
            Some(mode) if mode == "tab" => None,
            Some(mode) if mode == "split" && req.action.as_str() == "tab.attach" => {
                Some(split_options(args)?)
            }
            _ => return None,
        };
        if split.is_none() && (args.get("axis").is_some() || args.get("ratio").is_some()) {
            return None;
        }
        self.move_to_browser(tab, Some(destination), split, None, window, cx)
            .then(|| {
                json!({
                    "tab_id":tab.to_string(), "view_id":view, "window_id":destination.to_string(),
                    "moved":true, "attached":true, "split":split.is_some(),
                })
            })
    }

    pub(super) fn handle_window_broker_action(
        &mut self,
        env: BrokerRequestEnvelope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use omasium_protocol::ActionResponse;
        let req = &env.request;
        if !env.caller.is_owner() {
            let _ = env.reply_tx.send(ActionResponse::err(
                req,
                ActionStatus::Denied,
                "owner_only_action",
                "Window actions require owner authority",
            ));
            return;
        }
        let tab = req
            .target
            .tab_id
            .as_deref()
            .or_else(|| req.args.get("tab_id").and_then(|v| v.as_str()))
            .map_or_else(|| self.controller.active_tab_id(), |id| id.parse().ok());
        match req.action.as_str() {
            "tab.attach" | "tab.move" | "tab.reorder"
                if self.window_mode == WindowMode::Browser =>
            {
                if let Some(result) = self.broker_move(req, window, cx) {
                    let _ = env.reply_tx.send(ActionResponse::ok(req, result));
                } else {
                    fail(
                        Some(env),
                        "Specify a tab and one compatible destination. A split needs an unpaired active tab.",
                    );
                }
            }
            "tab.split" | "tab.swap_panes" | "tab.flip_split" | "tab.unsplit"
            | "tab.focus_pane" | "tab.split_ratio"
                if self.window_mode == WindowMode::Browser =>
            {
                if let Some(result) = self.broker_split(req.action.as_str(), &req.args, window, cx)
                {
                    let _ = env.reply_tx.send(ActionResponse::ok(req, result));
                } else {
                    fail(Some(env), "Invalid split options or unavailable panes");
                }
            }
            "tab.detach" if req.args.get("fold_rail").is_some_and(|v| !v.is_boolean()) => {
                fail(Some(env), "fold_rail must be a boolean")
            }
            "window.open" | "peek.open" | "pip.open" => {
                let mode = match req.action.as_str() {
                    "peek.open" => WindowMode::Peek,
                    "pip.open" => WindowMode::Pip,
                    _ => WindowMode::Browser,
                };
                let Some(page) = req.args.get("url").map_or_else(
                    || {
                        Some(if mode == WindowMode::Browser {
                            Page::Start
                        } else {
                            Page::from_stored_url(self.committed_address())
                        })
                    },
                    |v| v.as_str().and_then(Page::resolve),
                ) else {
                    fail(Some(env), "Invalid URL");
                    return;
                };
                open_omasium_window(
                    page,
                    Vec::new(),
                    None,
                    false,
                    self.render_preference,
                    None,
                    mode,
                    None,
                    Completion {
                        app: None,
                        reply: Some(env),
                        source: None,
                        ..Default::default()
                    },
                    cx,
                );
            }
            "peek.close" | "pip.close" if self.window_mode.is_minimal_chrome() => {
                window.remove_window();
                let _ = env
                    .reply_tx
                    .send(ActionResponse::ok(req, json!({"closed":true})));
            }
            "peek.promote" | "pip.toggle" if self.window_mode.is_minimal_chrome() => {
                if self.promote_live(window, cx) {
                    let _ = env.reply_tx.send(ActionResponse::ok(req, json!({"promoted":true,"opened":false, "tab_id":tab.map(|id|id.to_string())})));
                } else {
                    fail(Some(env), "No compatible destination window");
                }
            }
            "tab.detach" | "pip.toggle" if self.window_mode == WindowMode::Browser => {
                let mode = if req.action.as_str() == "pip.toggle" {
                    WindowMode::Pip
                } else {
                    WindowMode::Browser
                };
                if let Some(tab) = tab {
                    self.detach_into(tab, mode, Some(env), window, cx);
                } else {
                    fail(Some(env), "No active tab");
                }
            }
            _ => fail(Some(env), "Action unavailable for this window"),
        }
    }

    pub(super) fn open_new_browser_window(&mut self, page: Option<Page>, cx: &mut Context<Self>) {
        open_omasium_window(
            page.unwrap_or(Page::Start),
            Vec::new(),
            None,
            false,
            self.render_preference,
            None,
            WindowMode::Browser,
            None,
            Completion::default(),
            cx,
        );
    }

    pub(super) fn open_peek_window(&mut self, url: Option<String>, cx: &mut Context<Self>) {
        let url = url
            .as_deref()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| self.committed_address());
        open_omasium_window(
            Page::from_stored_url(url),
            Vec::new(),
            None,
            false,
            self.render_preference,
            None,
            WindowMode::Peek,
            None,
            Completion::default(),
            cx,
        );
    }

    fn take_transfer(
        &mut self,
        tab: TabId,
        allow_last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Payload> {
        if self.is_private_step_active() {
            return None;
        }
        let (transfer, effects) = if allow_last || self.window_mode.is_minimal_chrome() {
            self.controller.take_for_promotion(tab)
        } else {
            self.controller.detach_tab_live(tab)
        }
        .ok()?;
        if let Some(session) = cx.try_global::<Session>() {
            session.pause();
        }
        let snap = transfer
            .view_id
            .and_then(|id| self.detach_view_surface_for_transfer(id, window, cx));
        self.apply_engine_effects(effects, window, cx);
        if !self.window_mode.is_minimal_chrome() && self.controller.tab_count() != 0 {
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
            self.controller.save_session_snapshot();
        }
        cx.notify();
        Some((transfer, snap))
    }

    fn receive_transfer(
        &mut self,
        payload: &Payload,
        split: Option<(TabId, SplitOptions)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (transfer, surface) = payload;
        let Ok((_, mut fx)) = self.controller.attach_detached_tab(transfer) else {
            return false;
        };
        if let Some((primary, options)) = split {
            let Ok(split_fx) =
                self.controller
                    .split_existing_tabs(primary, transfer.tab_id, options)
            else {
                let _ = self.controller.take_for_promotion(transfer.tab_id);
                return false;
            };
            fx.extend(split_fx);
        }
        if let Some(snap) = surface
            && let Err(err) = self.attach_transferred_view_surface(snap.clone(), window, cx)
        {
            eprintln!("omasium: cannot attach live view: {err}");
            let _ = self.controller.take_for_promotion(transfer.tab_id);
            return false;
        }
        self.apply_engine_effects(fx, window, cx);
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
        true
    }

    fn restore_transfer(&mut self, payload: &Payload, window: &mut Window, cx: &mut Context<Self>) {
        let restored = self.receive_transfer(payload, None, window, cx);
        if restored && let Some(session) = cx.try_global::<Session>() {
            session.resume();
        }
        self.show_toast(
            if restored {
                "Move canceled. Tab restored here."
            } else {
                "Move failed. Previous checkpoint preserved."
            },
            window,
            cx,
        );
    }

    pub(super) fn detach_tab_to_new_window(
        &mut self,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.detach_into(tab, WindowMode::Browser, None, window, cx);
    }

    fn detach_into(
        &mut self,
        tab: TabId,
        mode: WindowMode,
        reply: Option<BrokerRequestEnvelope>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.tab_count() <= 1 {
            if mode != WindowMode::Pip || self.is_private_step_active() {
                self.show_toast("Already the only tab in this window", window, cx);
                fail(reply, "Cannot detach the only tab in a window");
                return;
            }
            self.open_page_in_new_tab(Page::Start, window, cx);
        }
        let undo = (mode == WindowMode::Browser)
            .then(|| self.return_slot(tab))
            .flatten();
        let Some(payload) = self.take_transfer(tab, false, window, cx) else {
            fail(reply, "Tab unavailable for transfer");
            return;
        };
        let page = Page::from_stored_url(&payload.0.url);
        let source = Some((window.window_handle(), cx.entity().downgrade()));
        open_omasium_window(
            page,
            Vec::new(),
            Some(payload),
            false,
            self.render_preference,
            None,
            mode,
            None,
            Completion {
                reply,
                source,
                undo,
                ..Default::default()
            },
            cx,
        );
    }

    pub(super) fn move_tab_to_other_window(
        &mut self,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.move_to_browser(tab, None, None, None, window, cx) {
            self.detach_tab_to_new_window(tab, window, cx);
        }
    }

    fn move_to_browser(
        &mut self,
        tab: TabId,
        requested: Option<WindowId>,
        split: Option<SplitOptions>,
        placement: Option<Placement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(private) = self.controller.tab(tab).map(|t| t.is_private) else {
            return false;
        };
        let target = cx.try_global::<OpenBrowserWindows>().and_then(|reg| {
            reg.entries.iter().rev().find_map(|(h, weak)| {
                if h.window_id() == window.window_handle().window_id() {
                    return None;
                }
                let shell = weak.upgrade()?;
                let dest = shell.read(cx);
                if let Some(Placement::Drop(target)) = placement {
                    match target {
                        RailDropTarget::BeforeTab(t) => {
                            dest.controller
                                .state()
                                .window(dest.controller.window_id())?
                                .tab_index(t)?;
                        }
                        RailDropTarget::IntoFolder(f) => {
                            if dest.controller.state().folder(f)?.kind
                                == omasium_core::FolderKind::Pinned
                            {
                                return None;
                            }
                        }
                        RailDropTarget::PinnedZone => return None,
                        RailDropTarget::OpenUnfiledZone => {}
                    }
                }
                let pair = if let Some(options) = split {
                    let primary = dest.controller.active_tab_id()?;
                    if dest.controller.tab(primary)?.split_pair_id.is_some() {
                        return None;
                    }
                    Some((primary, options))
                } else {
                    None
                };
                (dest.window_mode == WindowMode::Browser
                    && requested.is_none_or(|id| dest.controller.window_id() == id)
                    && !dest.is_private_step_active()
                    && dest.controller.is_private_workspace_active() == private)
                    .then_some((*h, shell, pair))
            })
        });
        let Some((handle, entity, pair)) = target else {
            return false;
        };
        let undo = self.return_slot(tab);
        let to = entity.read(cx).controller.window_id();
        let Some(payload) = self.take_transfer(tab, requested.is_some(), window, cx) else {
            return false;
        };
        let moved = handle
            .update(cx, |_, win, cx| {
                let accepted = entity.update(cx, |shell, cx| {
                    if !shell.receive_transfer(&payload, pair, win, cx) {
                        return false;
                    }
                    match placement {
                        Some(Placement::Drop(target)) => {
                            if let Ok(fx) = shell.controller.handle_rail_tab_drop(tab, target) {
                                shell.apply_engine_effects(fx, win, cx);
                            }
                        }
                        Some(Placement::Undo(slot)) => shell.restore_slot(slot, win, cx),
                        None => {}
                    }
                    true
                });
                if accepted {
                    win.activate_window();
                }
                accepted
            })
            .unwrap_or(false);
        if !moved {
            self.restore_transfer(&payload, window, cx);
            return false;
        }
        // An apparently empty window can still own tabs in other workspaces.
        let close_source = self.window_mode.is_minimal_chrome()
            || self
                .controller
                .state()
                .windows()
                .iter()
                .all(|w| w.tabs.is_empty());
        if !close_source && self.controller.tab_count() == 0 {
            self.open_page_in_new_tab(Page::Start, window, cx);
        }
        if let Some(session) = cx.try_global::<Session>() {
            if close_source {
                session.close(window.window_handle().window_id().as_u64());
            }
            session.resume();
        }
        if let Some(slot) = undo
            && !matches!(placement, Some(Placement::Undo(_)))
        {
            cx.set_global(LastMove(Some((slot, to, close_source))));
        }
        if close_source {
            window.remove_window();
        }
        true
    }

    pub(super) fn toggle_floating_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.window_mode.is_minimal_chrome() {
            self.promote_peek_to_main(window, cx);
        } else if let Some(tab) = self.controller.active_tab_id() {
            self.detach_into(tab, WindowMode::Pip, None, window, cx);
        }
    }

    fn promote_live(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.window_mode.is_minimal_chrome() {
            return false;
        }
        if let Some(tab) = self.controller.active_tab_id()
            && self.move_to_browser(tab, None, None, None, window, cx)
        {
            return true;
        }
        // A standalone Peek can expand in place. Never silently reopen the URL
        // in another process, which would discard unsaved document state.
        if self.is_private_step_active() {
            return false;
        }
        if self.window_mode == WindowMode::Pip
            && let Some(view) = self.controller.active_view_id()
        {
            self.send_host_command(shell::host_protocol::HostCommand::SetFloatingVideo {
                view_id: view.raw(),
                active: false,
            });
        }
        self.window_mode = WindowMode::Browser;
        self.app_launch = None;
        window.set_app_id(WindowMode::Browser.app_id());
        self.controller.set_rail_folded(false);
        self.show_toast(
            "Expanded this window. Existing storage scope retained.",
            window,
            cx,
        );
        cx.notify();
        true
    }

    pub(super) fn promote_peek_to_main(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.promote_live(window, cx);
    }
}
