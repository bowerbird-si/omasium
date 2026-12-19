//! Preview the immutable input before writing. Undo checks the revision of each
//! affected bookmark so edits from another window are never silently reverted.
use super::*;
use omasium_library::{NetscapeParseOptions, ParsedNetscapeBookmarks};
use omasium_store::BookmarkRecord;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct BookmarkUndo {
    profile: omasium_core::ProfileId,
    changes: Vec<(BookmarkRecord, Option<BookmarkRecord>)>,
}

impl Shell {
    pub(crate) fn prepare_bookmarks(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_private_workspace_active() {
            self.show_toast("Choose an ordinary profile to import bookmarks", window, cx);
            return;
        }
        let profile = self.controller.active_profile_id();
        let name = self.controller.active_profile_name();
        let opts = NetscapeParseOptions::new(profile, self.now_wall_ms());
        let existing: BTreeSet<_> = self
            .controller
            .saved_bookmarks()
            .into_iter()
            .map(|b| b.canonical_url)
            .collect();
        let task =
            cx.background_spawn(async move { omasium_library::migration::prepare(&path, &opts) });
        cx.spawn_in(window,async move |this,cx|{
            let parsed=match task.await {
                Ok(data)=>data,
                Err(err)=>{
                    let _=this.update_in(cx,|shell,window,cx|shell.show_toast(format!("Bookmark import failed. {err}"),window,cx));
                    return;
                }
            };
            let mut seen=existing;
            let mut folders=BTreeSet::new();
            let mut inserted=0;
            for b in &parsed.saved_bookmarks {
                if seen.insert(b.canonical_url.clone()) {inserted+=1;}
                if !b.path_tag.is_empty() { folders.insert(&b.path_tag); }
            }
            let duplicates=parsed.saved_bookmarks.len()-inserted;
            let details=format!("{inserted} new · {duplicates} matching URLs to update · {} folders · {} skipped. The source stays unchanged.",folders.len(),parsed.skipped.len());
            let Ok(Some(prompt))=this.update_in(cx,|shell,window,cx| {
                if shell.controller.active_profile_id()!=profile || shell.controller.is_private_workspace_active() { return None; }
                if parsed.saved_bookmarks.is_empty() {shell.show_toast("No supported bookmarks found",window,cx); return None;}
                Some(window.prompt(gpui::PromptLevel::Info,&format!("Merge bookmarks into {name}?"),Some(&details),
                    &[gpui::PromptButton::cancel("Cancel"),gpui::PromptButton::ok("Import")],cx))
            }) else {return;};
            if prompt.await!=Ok(1) {return;}
            let _=this.update_in(cx,|shell,window,cx| {
                if shell.controller.active_profile_id()!=profile || shell.controller.is_private_workspace_active() {
                    shell.show_toast("Profile changed. Import canceled.",window,cx);return;
                }
                shell.merge_bookmarks(parsed,window,cx);
            });
        }).detach();
    }

    fn merge_bookmarks(
        &mut self,
        parsed: ParsedNetscapeBookmarks,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = self.controller.active_profile_id();
        let before: BTreeMap<_, _> = self
            .controller
            .saved_bookmarks()
            .into_iter()
            .map(|rec| (rec.id, rec))
            .collect();
        match self.controller.import_prepared_bookmarks(parsed) {
            Ok(result) => {
                let ids: BTreeSet<_> = result.persisted_bookmarks.iter().map(|b| b.id).collect();
                let changes = self
                    .controller
                    .saved_bookmarks()
                    .into_iter()
                    .filter(|b| ids.contains(&b.id))
                    .map(|rec| {
                        let old = before.get(&rec.id).cloned();
                        (rec, old)
                    })
                    .collect();
                self.bookmark_undo = Some(BookmarkUndo { profile, changes });
                self.invalidate_chrome_flags_cache();
                self.show_toast(
                    format!(
                        "Added {} · updated {}. Undo last bookmark import in the command palette.",
                        result.inserted_count, result.updated_count
                    ),
                    window,
                    cx,
                );
            }
            Err(err) => self.show_toast(format!("Import failed. {err}"), window, cx),
        }
    }

    pub(crate) fn undo_bookmark_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(batch) = self.bookmark_undo.as_ref().filter(|b| {
            b.profile == self.controller.active_profile_id()
                && !self.controller.is_private_workspace_active()
        }) else {
            self.show_toast("No import to undo in this profile and window", window, cx);
            return;
        };
        let now = self.now_wall_ms();
        let Some(store) = self.controller.store_mut() else {
            return;
        };
        match store.undo_bookmark_batch(&batch.changes, now) {
            Ok(()) => {
                if self.config_manager.config().sync.mode == omasium_config::SyncMode::Folder {
                    let mut sync = self.sync_manager.borrow_mut();
                    for (created, old) in &batch.changes {
                        if let Some(old) = old {
                            sync.record_bookmark_upsert(old, now);
                        } else {
                            sync.record_bookmark_delete(&created.id.to_string(), now);
                        }
                    }
                }
                self.bookmark_undo = None;
                self.invalidate_chrome_flags_cache();
                self.show_toast("Bookmark import undone", window, cx);
            }
            Err(err) => self.show_toast(format!("Cannot undo import. {err}"), window, cx),
        }
    }
}
