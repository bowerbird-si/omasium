//! Profile-scoped, review-before-forget controls for the committed site.
use super::*;
use omasium_store::store::{SiteCategory, SiteRecords};
use shell::cef_engine::origin_from_url;

pub(crate) struct SitePreview {
    view: ViewId,
    document: u64,
    records: SiteRecords,
    confirm: Option<SiteCategory>,
}
impl Shell {
    pub(crate) fn preview_site(&self) -> Option<SitePreview> {
        let view = self.controller.active_view_id()?;
        if self.controller.view_is_private(view) || self.is_private_step_active() {
            return None;
        }
        let origin = origin_from_url(self.committed_address())?;
        let records = self
            .controller
            .store()?
            .preview_site_records(self.controller.active_profile_id(), &origin)
            .ok()?;
        Some(SitePreview {
            view,
            document: self.active_view()?.document_id(),
            records,
            confirm: None,
        })
    }

    fn current_site_preview(&self) -> Option<&SitePreview> {
        let p = self.site_preview.as_ref()?;
        (self.chrome.overlay == Some(OverlayKind::Dialog)
            && self.controller.active_view_id() == Some(p.view)
            && !self.is_private_step_active()
            && !self.controller.view_is_private(p.view)
            && self.active_view()?.document_id() == p.document
            && self.controller.active_profile_id().as_ulid().to_string() == p.records.profile()
            && origin_from_url(self.committed_address())?.as_str() == p.records.origin())
        .then_some(p)
    }

    fn forget_site_records(
        &mut self,
        category: SiteCategory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(preview) = self.current_site_preview() else {
            return;
        };
        if preview.confirm != Some(category) {
            if let Some(p) = &mut self.site_preview {
                p.confirm = Some(category);
            }
            cx.notify();
            return;
        }
        let now = self.controller.state().now_wall_ms();
        let records = preview.records.clone();
        let Some(store) = self.controller.store_mut() else {
            return;
        };
        let outcome = store.clear_reviewed_site_records(&records, category, now);
        self.site_preview = self.preview_site();
        let message = match outcome {
            Ok(count) => {
                format!("Removed {count} saved records. Cookies and active sessions are unchanged.")
            }
            Err(e) => format!("Could not remove records. {e}"),
        };
        self.show_toast(&message, window, cx);
        cx.notify();
    }

    pub(crate) fn site_details(
        &self,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .text_size(px(theme.text_meta()))
            .text_color(rgb(theme.secondary));
        let Some(p) = self.current_site_preview() else {
            return card;
        };
        let permissions = p
            .records
            .permissions()
            .iter()
            .map(|r| format!("{} {}", r.permission, r.decision.as_str()))
            .collect::<Vec<_>>()
            .join(" · ");
        card = card.child(format!(
            "{} · {}",
            self.controller.active_profile_name(),
            p.records.origin()
        ));
        if !permissions.is_empty() {
            card = card.child(permissions);
        }
        for (category, count, id, label) in [
            (
                SiteCategory::History,
                p.records.visit_count(),
                "forget-site-visits",
                "Forget recent visits",
            ),
            (
                SiteCategory::Permissions,
                p.records.permissions().len(),
                "forget-site-permissions",
                "Reset saved permissions",
            ),
        ] {
            if count == 0 {
                continue;
            }
            let confirming = p.confirm == Some(category);
            let text = if confirming {
                format!("Confirm · {label} ({count})")
            } else {
                format!("{label} ({count})")
            };
            card = card.child(
                div()
                    .id(id)
                    .role(Role::Button)
                    .aria_label(text.clone())
                    .child(text)
                    .text_color(rgb(if confirming {
                        theme.danger
                    } else {
                        theme.accent
                    }))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.forget_site_records(category, window, cx)
                    })),
            );
        }
        if p.confirm.is_some() {
            card=card.child("Only the records shown here will be removed. Cookies, files and live sessions stay intact. Esc cancels.");
        }
        card
    }
}
