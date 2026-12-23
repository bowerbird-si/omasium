//! `omasium-core`'s [`Engine`] over the shared `omasium-cef` helper.
//!
//! Commands go straight to the helper socket. Answers arrive on the control thread and are turned
//! into [`EngineEvent`]s by the shell, which queues them here for `process_engine_events`.
use crate::engine::HostSender;
use crate::shell::host_protocol::HostCommand;
use omasium::{Control, PageBounds, PageLayout, Route};
use omasium_engine::{
    BeforeUnloadDecision, CloseMode, ContextId, ContextSpec, CreateViewSpec, DocumentId, Engine,
    EngineCapabilities, EngineError, EngineEvent, InputEvent, TabLifecycleOp, ViewId,
    WebLifecycleState,
};
use std::collections::HashMap;

pub struct CefEngine {
    /// `None` in headless scenes: the tab model runs, nothing is spawned.
    pub host: Option<HostSender>,
    pub layout: PageLayout,
    pub fps: u32,
    revisions: HashMap<ViewId, u64>,
    next_view: u64,
    next_context: u64,
    /// A view the helper already made (`target="_blank"`), to be taken by the next `create_view`.
    adopt: Option<ViewId>,
    events: Vec<EngineEvent>,
}

impl CefEngine {
    pub fn new(host: Option<HostSender>, fps: u32) -> Self {
        Self {
            host,
            layout: PageLayout::new(1, PageBounds::new(0.0, 0.0, 1024.0, 768.0), 2.0),
            fps,
            revisions: HashMap::new(),
            next_view: 1,
            next_context: 1,
            adopt: None,
            events: Vec::new(),
        }
    }

    pub fn adopt_next(&mut self, view: ViewId) {
        self.adopt = Some(view);
    }

    pub fn push_event(&mut self, event: EngineEvent) {
        self.events.push(event);
    }

    fn command(&self, command: HostCommand) {
        if let Some(host) = &self.host {
            host.send(&command);
        }
    }

    fn control(&self, view: ViewId, control: Control) -> Result<(), EngineError> {
        if !self.revisions.contains_key(&view) {
            return Err(EngineError::UnknownView(view));
        }
        self.command(HostCommand::ViewControl {
            view_id: view.raw(),
            control,
        });
        Ok(())
    }

    /// Creates `view` in the helper; also used to rebuild every tab after the helper restarts.
    pub fn send_create(&self, view: ViewId, url: &str, hidden: bool) -> Result<(), EngineError> {
        let route = Route::resolve_navigable(url)
            .or_else(|| Route::from_address_input(url))
            .ok_or_else(|| EngineError::InvalidUrl(url.to_owned()))?;
        self.command(HostCommand::CreateView {
            view_id: view.raw(),
            route,
            layout: self.layout,
            target_fps: self.fps,
            initially_hidden: hidden,
            a11y_enabled: false,
            is_private: false,
            profile_storage_key: None,
        });
        Ok(())
    }

    /// Every live view gets the page's new size. Hidden ones too, so a tab switch shows a frame
    /// that already fits.
    pub fn resize(&mut self, layout: PageLayout) {
        self.layout = layout;
        for view in self.revisions.keys() {
            self.command(HostCommand::ViewControl {
                view_id: view.raw(),
                control: Control::Resize(layout),
            });
        }
    }
}

impl Engine for CefEngine {
    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            supports_accelerated_surfaces: true,
            supports_cooperative_close: true,
            ..EngineCapabilities::default()
        }
    }

    fn create_context(&mut self, _: ContextSpec) -> Result<ContextId, EngineError> {
        // One shared, isolated profile: containers are out of scope for the experiment.
        let id = ContextId::new(self.next_context);
        self.next_context += 1;
        Ok(id)
    }

    fn destroy_context(&mut self, _: ContextId) -> Result<(), EngineError> {
        Ok(())
    }

    fn create_view(&mut self, spec: CreateViewSpec) -> Result<ViewId, EngineError> {
        if let Some(view) = self.adopt.take() {
            self.revisions.insert(view, 0);
            // The helper sized it like its opener; tell it whether it is on screen.
            self.command(HostCommand::SetHidden {
                view_id: view.raw(),
                hidden: spec.initially_hidden,
            });
            return Ok(view);
        }
        let view = ViewId::new(self.next_view);
        self.send_create(
            view,
            spec.initial_url.as_deref().unwrap_or("about:blank"),
            spec.initially_hidden,
        )?;
        self.next_view += 1;
        self.revisions.insert(view, 0);
        Ok(view)
    }

    fn navigate(&mut self, view: ViewId, url: &str) -> Result<(), EngineError> {
        let route = Route::from_address_input(url)
            .ok_or_else(|| EngineError::InvalidUrl(url.to_owned()))?;
        self.control(view, Control::Navigate(route))
    }

    fn reload(&mut self, view: ViewId) -> Result<(), EngineError> {
        self.control(view, Control::Reload)
    }

    fn go_back(&mut self, view: ViewId) -> Result<(), EngineError> {
        self.control(view, Control::Back)
    }

    fn go_forward(&mut self, view: ViewId) -> Result<(), EngineError> {
        self.control(view, Control::Forward)
    }

    fn stop_load(&mut self, view: ViewId) -> Result<(), EngineError> {
        self.control(view, Control::StopLoad)
    }

    fn apply_lifecycle_op(&mut self, view: ViewId, op: TabLifecycleOp) -> Result<(), EngineError> {
        let view_id = view.raw();
        if !self.revisions.contains_key(&view) {
            return Err(EngineError::UnknownView(view));
        }
        match op {
            TabLifecycleOp::Show => self.command(HostCommand::SetHidden {
                view_id,
                hidden: false,
            }),
            TabLifecycleOp::Hide => self.command(HostCommand::SetHidden {
                view_id,
                hidden: true,
            }),
            TabLifecycleOp::SetFocus(focus) => self.control(view, Control::Focus(focus))?,
            TabLifecycleOp::SetWebLifecycleState { state, .. } => {
                self.command(HostCommand::SetWebLifecycleState {
                    view_id,
                    frozen: state == WebLifecycleState::Frozen,
                });
            }
            TabLifecycleOp::Close { mode, .. } => {
                self.revisions.remove(&view);
                self.command(HostCommand::CloseView {
                    view_id,
                    forced: mode == CloseMode::Forced,
                });
            }
            TabLifecycleOp::SetFrameRate(fps) => self.control(view, Control::SetFrameRate(fps))?,
            // The shell sizes views itself, from the measured page rectangle.
            TabLifecycleOp::Resize(_) => {}
        }
        Ok(())
    }

    fn bump_activity_revision(&mut self, view: ViewId) -> Result<u64, EngineError> {
        let revision = self
            .revisions
            .get_mut(&view)
            .ok_or(EngineError::UnknownView(view))?;
        *revision += 1;
        Ok(*revision)
    }

    fn respond_before_unload(
        &mut self,
        view: ViewId,
        decision: BeforeUnloadDecision,
    ) -> Result<(), EngineError> {
        self.command(HostCommand::RespondBeforeUnload {
            view_id: view.raw(),
            allow: decision == BeforeUnloadDecision::Proceed,
        });
        Ok(())
    }

    fn send_input(&mut self, _: ViewId, _: DocumentId, _: InputEvent) -> Result<(), EngineError> {
        Err(EngineError::Unsupported(
            "page input goes through page::PageInput".into(),
        ))
    }

    fn drain_events(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.events)
    }
}
