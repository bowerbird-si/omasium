//! Profile-scoped, review-before-forget controls for the committed site.
use super::*;
use omasium_store::store::{SiteCategory, SiteRecords};
use shell::cef_engine::origin_from_url;

#[derive(Clone, Copy, PartialEq)]
enum Clear {
    Saved(SiteCategory),
    Cookies,
    Storage,
    Cache,
}

impl Clear {
    fn storage_types(self) -> Option<&'static str> {
        match self {
            Self::Saved(_) => None,
            Self::Cookies => Some("cookies"),
            Self::Storage => {
                Some("local_storage,indexeddb,file_systems,service_workers,storage_buckets")
            }
            Self::Cache => Some("cache_storage"),
        }
    }

    fn warning(self) -> &'static str {
        match self {
            Self::Saved(_) => "Only the reviewed records will be removed.",
            Self::Cookies => "You may be signed out on this site and related subdomains.",
            Self::Storage => {
                "Clears local data, offline files and service workers. Unsynced changes may be lost."
            }
            Self::Cache => {
                "Removes the site icon and Cache Storage used by web apps. The shared HTTP cache stays intact."
            }
        }
    }
}

pub(crate) struct SitePreview {
    view: ViewId,
    document: u64,
    records: SiteRecords,
    confirm: Option<Clear>,
    clearing: bool,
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
            clearing: false,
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
        category: Clear,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(preview) = self.current_site_preview() else {
            return;
        };
        if preview.clearing {
            return;
        }
        if preview.confirm != Some(category) {
            if let Some(p) = &mut self.site_preview {
                p.confirm = Some(category);
            }
            cx.notify();
            return;
        }
        let Clear::Saved(category) = category else {
            let origin = preview.records.origin().to_owned();
            let view = preview.view;
            let document = preview.document;
            let profile = self.controller.active_profile_id();
            let Some(sender) = self.host.as_ref().map(LiveHost::sender) else {
                self.show_toast(
                    "Cannot clear data while the engine is unavailable.",
                    window,
                    cx,
                );
                return;
            };
            let bridge = Arc::clone(&self.cdp_bridge);
            let params =
                serde_json::json!({"origin":origin, "storageTypes":category.storage_types()});
            if let Some(p) = &mut self.site_preview {
                p.clearing = true;
            }
            cx.notify();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        bridge.call(
                            &sender,
                            view.raw(),
                            "Storage.clearDataForOrigin",
                            params,
                            None,
                            Duration::from_secs(8),
                        )
                    })
                    .await;
                let _ = this.update(cx, |shell, cx| {
                    if result.is_ok() && category == Clear::Cache {
                        shell.clear_site_icon(profile, &origin);
                    }
                    if shell
                        .current_site_preview()
                        .is_some_and(|p| p.view == view && p.document == document && p.clearing)
                    {
                        shell.site_preview = shell.preview_site();
                    }
                    let message = if result.is_ok() {
                        "Site data cleared. Reload the page to see changes."
                    } else {
                        "Could not confirm removal. Check the site before retrying."
                    };
                    shell.show_timed_hint(message, Duration::from_secs(6), cx);
                    cx.notify();
                });
            })
            .detach();
            return;
        };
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
        if p.clearing {
            return card.child("Clearing site data…");
        }
        for (category, count, id, label) in [
            (
                Clear::Saved(SiteCategory::History),
                Some(p.records.visit_count()),
                "forget-site-visits",
                "Forget recent visits",
            ),
            (
                Clear::Saved(SiteCategory::Permissions),
                Some(p.records.permissions().len()),
                "forget-site-permissions",
                "Reset saved permissions",
            ),
            (Clear::Cookies, None, "clear-site-cookies", "Clear cookies"),
            (
                Clear::Storage,
                None,
                "clear-site-storage",
                "Clear persistent storage",
            ),
            (
                Clear::Cache,
                None,
                "clear-site-cache",
                "Clear Cache Storage and icon",
            ),
        ] {
            if count == Some(0) {
                continue;
            }
            let confirming = p.confirm == Some(category);
            let label = count.map_or_else(|| label.to_owned(), |n| format!("{label} ({n})"));
            let text = if confirming {
                format!("Confirm · {label}")
            } else {
                label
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
        let hint = p.confirm.map_or_else(
            || "Select an action to review its effect before clearing data.".to_owned(),
            |action| format!("{} Press Esc to cancel.", action.warning()),
        );
        card.child(div().h(px(56.)).child(hint))
    }
}
