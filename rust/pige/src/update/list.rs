//! The conversation list: folder selection, sync and search.

use super::*;

impl App {
    pub(super) fn update_list(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SelectAllInboxes => {
                self.drawer_open = false;
                return snapshot_task(api::select_unified());
            }
            Message::SelectFolder(folder) => {
                // Picking a folder folds "More" again; the folder itself now
                // counts as recent and stays listed above it.
                self.more_open.clear();
                return self.select_folder(folder);
            }
            Message::ToggleAccount(account) => {
                if !self.collapsed.remove(&account) {
                    self.collapsed.insert(account);
                }
            }
            Message::ToggleMoreFolders(account) => {
                if !self.more_open.remove(&account) {
                    self.more_open.insert(account);
                }
            }
            Message::LoadOlder => {
                if self.snapshot.unified_selected {
                    return snapshot_task(api::load_older_unified());
                }
                if let Some(folder) = self.snapshot.selected_folder.clone() {
                    return snapshot_task(async move { api::load_older(&folder).await });
                }
            }
            Message::SyncNow | Message::Refresh => {
                return synced_with_prefetch(api::sync_all());
            }
            Message::AutoSync => {
                if !self.syncing() {
                    return Task::perform(api::sync_all(), Message::AutoSynced);
                }
            }
            Message::AutoSynced(result) => {
                if let Ok(snapshot) = result {
                    self.apply_snapshot(snapshot);
                    return prefetch_task();
                }
            }
            Message::Synced(result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    return prefetch_task();
                }
                Err(error) => return self.show_toast(error),
            },
            Message::OpenSearch => self.search_open = true,
            Message::CloseSearch => {
                self.search_open = false;
                self.search.clear();
                self.search_results.clear();
            }
            Message::SearchChanged(query) => {
                self.search = query;
                return self.run_search();
            }
            Message::SearchScopeChanged(scope) => {
                self.search_scope = scope;
                return self.run_search();
            }
            Message::SearchResults {
                query,
                scope,
                result,
            } => {
                if query == self.search && scope == self.search_scope {
                    match result {
                        Ok(hits) => self.search_results = hits,
                        Err(error) => return self.show_toast(error),
                    }
                }
            }
            Message::MarkAllRead => {
                return snapshot_task(async move { api::mark_all_read().await });
            }
            #[allow(unreachable_patterns)]
            other => unreachable!("list: unrouted message {other:?}"),
        }

        Task::none()
    }
}
