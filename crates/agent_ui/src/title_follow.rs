//! CPZed: an attach thread's title follows its session's name.
//!
//! Threads are created with `--title <session name>`, which pins
//! `custom_title`; renaming the session (`claude` shows the new name in
//! `state.json`) used to leave the thread behind. The poller feeds each
//! poll's `state.json` names to [`Follower`]; a thread is renamed only when
//! nobody customised its title (it still shows the name we last saw).

use std::collections::BTreeMap;

use gpui::{App, SharedString};

use crate::terminal_thread_metadata_store::TerminalThreadMetadataStore;

/// The last session name seen per thread id (first sight only records).
#[derive(Default)]
pub struct Follower {
    seen: BTreeMap<String, String>,
}

impl Follower {
    /// `name`: the session name now; `custom`: the thread's current
    /// `custom_title`. Returns the title to set, if any.
    ///
    /// A blank or absent custom title counts as uncustomised: the store drops a
    /// custom title that equals the live terminal title, so it is `None`
    /// right after a follow whose name matches that title.
    pub fn decide(&mut self, thread: &str, name: &str, custom: Option<&str>) -> Option<String> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let Some(previous) = self.seen.insert(thread.to_string(), name.to_string()) else {
            return None;
        };
        if previous == name {
            return None;
        }
        let uncustomised = custom.map_or(true, |custom| {
            let custom = custom.trim();
            custom.is_empty() || custom == previous
        });
        uncustomised.then(|| name.to_string())
    }

    /// Forget threads that are no longer polled.
    pub fn retain(&mut self, live: impl Fn(&str) -> bool) {
        self.seen.retain(|thread, _| live(thread));
    }
}

/// Applies the rename to the persisted thread and to its live panel. Called
/// from the poll with the names read this poll (thread id -> session name).
/// `live`: every attach thread that still exists. A thread keeps its last seen
/// name through polls that read no name (failed fetch, missing or torn
/// `state.json`), so a rename during such a gap is still followed.
pub fn apply(
    follower: &mut Follower,
    names: &BTreeMap<String, String>,
    live: impl Fn(&str) -> bool,
    cx: &mut App,
) {
    follower.retain(live);
    let Some(store) = TerminalThreadMetadataStore::try_global(cx) else {
        return;
    };
    for (thread, name) in names {
        let Some(metadata) = store
            .read(cx)
            .entries()
            .find(|metadata| metadata.terminal_id.to_key_string() == *thread)
            .cloned()
        else {
            continue;
        };
        let custom = metadata
            .custom_title
            .as_ref()
            .map(|title| title.to_string());
        let Some(title) = follower.decide(thread, name, custom.as_deref()) else {
            continue;
        };
        let title = SharedString::from(title);
        rename_panels(thread, &title, cx);
        store.update(cx, |store, cx| {
            store.rename_terminal(metadata.terminal_id, title, cx)
        });
    }
}

fn rename_panels(thread: &str, title: &SharedString, cx: &mut App) {
    let Some(state) = workspace::AppState::try_global(cx) else {
        return;
    };
    let workspaces: Vec<_> = state
        .workspace_store
        .read(cx)
        .workspaces()
        .cloned()
        .collect();
    for workspace in workspaces {
        let Some(workspace) = workspace.upgrade() else {
            continue;
        };
        let Some(panel) = workspace.read(cx).panel::<crate::AgentPanel>(cx) else {
            continue;
        };
        panel.update(cx, |panel, cx| {
            let Some(id) = panel
                .terminals(cx)
                .into_iter()
                .map(|info| info.id)
                .find(|id| id.to_key_string() == thread)
            else {
                return;
            };
            panel.rename_terminal(id, title.clone(), cx);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_sight_records_without_renaming() {
        let mut f = Follower::default();
        assert_eq!(f.decide("t", "mgr", Some("mgr")), None);
        assert_eq!(f.decide("t", "mgr", Some("mgr")), None);
    }

    #[test]
    fn rename_of_an_uncustomised_thread_is_followed() {
        let mut f = Follower::default();
        f.decide("t", "mgr", Some("mgr"));
        assert_eq!(
            f.decide("t", "mgr-core", Some("mgr")),
            Some("mgr-core".into())
        );
        // The store now holds the new name; a further rename follows again.
        assert_eq!(
            f.decide("t", "mgr-2", Some("mgr-core")),
            Some("mgr-2".into())
        );
        // Custom title dropped because it matched the terminal title.
        assert_eq!(f.decide("t", "mgr-3", None), Some("mgr-3".into()));
        assert_eq!(f.decide("t", "mgr-4", Some(" ")), Some("mgr-4".into()));
    }

    #[test]
    fn a_user_customised_title_is_never_overwritten() {
        let mut f = Follower::default();
        f.decide("t", "mgr", Some("my own title"));
        assert_eq!(f.decide("t", "mgr-core", Some("my own title")), None);
        // Still tracked: the name moved on, so the next rename compares
        // against "mgr-core", and the custom title still differs.
        assert_eq!(f.decide("t", "mgr-x", Some("my own title")), None);
    }

    #[test]
    fn a_gap_in_reads_does_not_forget_the_last_name() {
        let mut f = Follower::default();
        f.decide("t", "mgr", Some("mgr"));
        // Polls with no name read: pruning is by the live set only.
        f.retain(|_| true);
        assert_eq!(
            f.decide("t", "mgr-core", Some("mgr")),
            Some("mgr-core".into())
        );
    }

    #[test]
    fn blank_names_change_nothing_and_threads_are_independent() {
        let mut f = Follower::default();
        f.decide("a", "x", Some("x"));
        f.decide("b", "y", Some("y"));
        assert_eq!(f.decide("a", " ", Some("x")), None);
        assert_eq!(f.decide("a", "x2", Some("x")), Some("x2".into()));
        assert_eq!(f.decide("b", "y", Some("y")), None);
        f.retain(|t| t == "a");
        assert_eq!(f.decide("b", "y2", Some("y")), None); // forgotten: first sight
    }
}
