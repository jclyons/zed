//! CPZed: live stale marking for `claude attach` terminal threads (L1).
//!
//! Each 5 s poll classifies the session behind every local attach thread as
//! live / stopped / dead / unknown. A thread whose session is gone is marked
//! stale (persisted through `TerminalRestoreStore`, `[stale] ` title,
//! `--agent-list` `stale: true`) without any click; a session that is live
//! again clears the mark. Marking is debounced (two consecutive polls) so a
//! respawn gap never flickers. Unknown (CLI timeout, garbage, unreadable job
//! file) never changes anything. Nothing here reattaches or restarts a
//! session: that is L2/L3.

use std::collections::BTreeMap;
use std::path::Path;

use gpui::{App, Entity};

use crate::agent_panel::AgentPanel;
use crate::terminal_restore_store::{TerminalRestoreState, TerminalRestoreStore};
use crate::terminal_thread_metadata_store::TerminalThreadMetadataStore;

/// Polls in a row that must report the same gone-class before it is marked.
pub const DEBOUNCE_POLLS: u8 = 2;

pub const STALE_PREFIX: &str = "[stale] ";
pub const STOPPED_PREFIX: &str = "[stopped] ";

/// What one poll says about a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// In `claude agents --json` (and not stopped/failed in its state.json).
    Live,
    /// Deliberately stopped: state.json `stopped`, or its job dir was removed.
    Stopped,
    /// Not running and not stopped (includes `failed`).
    Dead,
    /// Could not tell (CLI timeout, garbage, unreadable job file).
    Unknown,
}

/// What a thread shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Marker {
    #[default]
    Live,
    Stale,
    Stopped,
}

impl Marker {
    pub fn of(state: &TerminalRestoreState) -> Self {
        match (state.stale, state.stopped) {
            (false, _) => Self::Live,
            (true, false) => Self::Stale,
            (true, true) => Self::Stopped,
        }
    }

    pub fn prefix(self) -> Option<&'static str> {
        match self {
            Self::Live => None,
            Self::Stale => Some(STALE_PREFIX),
            Self::Stopped => Some(STOPPED_PREFIX),
        }
    }
}

/// `title` with any lifecycle prefix removed.
pub fn strip_marker(title: &str) -> &str {
    title
        .strip_prefix(STALE_PREFIX)
        .or_else(|| title.strip_prefix(STOPPED_PREFIX))
        .unwrap_or(title)
}

/// `title` carrying exactly the prefix of `marker` (none for live).
pub fn with_marker(title: &str, marker: Marker) -> String {
    format!("{}{}", marker.prefix().unwrap_or(""), strip_marker(title))
}

fn is_job_id(target: &str) -> bool {
    target.len() >= 6 && target.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Classify the session `target` (as typed in `claude attach <target>`).
/// `agents_json` is the plain `claude agents --json`; `jobs_dir` is
/// `~/.claude/jobs` (blocking reads: call off the UI thread).
pub fn classify(agents_json: Option<&str>, jobs_dir: Option<&Path>, target: &str) -> Class {
    use crate::terminal_attention::find_session;
    let Some(json) = agents_json else {
        return Class::Unknown;
    };
    let Some(found) = find_session(json, target) else {
        return Class::Unknown; // not the expected JSON
    };
    let job_state = |id: &str| -> Option<Option<String>> {
        let dir = jobs_dir?;
        // Outer None: no readable state.json. Inner: its `state` field.
        crate::job_state::JobState::read(dir, id).map(|job| job.state)
    };
    if found.is_some() {
        // In the live list: only an explicit stopped/failed state.json overrides.
        let id = crate::terminal_attention::find_session_id(json, target);
        return match id.and_then(|id| job_state(&id)).flatten().as_deref() {
            Some("stopped") => Class::Stopped,
            Some("failed") => Class::Dead,
            _ => Class::Live,
        };
    }
    // Not in the list: stopped, removed, or dead.
    let Some(dir) = jobs_dir else {
        return Class::Dead;
    };
    if !is_job_id(target) {
        return Class::Dead; // a name: no job dir to consult
    }
    if !dir.is_dir() {
        return Class::Unknown; // jobs dir itself missing/unreadable
    }
    if !dir.join(target).exists() {
        return Class::Stopped; // `claude rm` removed the job
    }
    match job_state(target) {
        None => Class::Unknown, // state.json missing or garbage
        Some(Some(state)) if state == "stopped" => Class::Stopped,
        Some(_) => Class::Dead,
    }
}

/// Per-thread debounce of gone-classes.
#[derive(Default)]
pub struct Tracker {
    pending: BTreeMap<String, (Class, u8)>,
}

impl Tracker {
    /// Feed one poll's class for a thread currently showing `current`;
    /// returns the marker to switch to, if any.
    pub fn observe(&mut self, thread: &str, class: Class, current: Marker) -> Option<Marker> {
        let wanted = match class {
            Class::Unknown => return None, // never changes state, keeps the count
            Class::Live => {
                self.pending.remove(thread);
                return (current != Marker::Live).then_some(Marker::Live);
            }
            Class::Dead => Marker::Stale,
            Class::Stopped => Marker::Stopped,
        };
        let count = match self.pending.get(thread) {
            Some((seen, count)) if *seen == class => count.saturating_add(1),
            _ => 1,
        };
        self.pending.insert(thread.to_string(), (class, count));
        (count >= DEBOUNCE_POLLS && current != wanted).then_some(wanted)
    }

    /// Forget threads that are no longer polled.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.pending.retain(|thread, _| keep(thread));
    }
}

/// Apply one poll's classes: marks/clears through `TerminalRestoreStore::set`,
/// rewrites the thread's title prefix, and syncs an open panel's flag.
pub fn apply(
    tracker: &Entity<crate::terminal_attention::TerminalAttention>,
    classes: &BTreeMap<String, Class>,
    cx: &mut App,
) {
    let Some(restore) = TerminalRestoreStore::try_global(cx) else {
        return;
    };
    let states: BTreeMap<String, TerminalRestoreState> = classes
        .keys()
        .map(|thread| (thread.clone(), restore.read(cx).state(thread)))
        .collect();
    let mut changes = Vec::new();
    tracker.update(cx, |attention, _| {
        let tracker = attention.lifecycle_mut();
        tracker.retain(|thread| classes.contains_key(thread));
        for (thread, class) in classes {
            let state = states[thread].clone();
            if let Some(marker) = tracker.observe(thread, *class, Marker::of(&state)) {
                changes.push((thread.clone(), state, marker));
            }
        }
    });
    for (thread, state, marker) in changes {
        restore.update(cx, |store, cx| {
            store.set(
                &thread,
                TerminalRestoreState {
                    stale: marker != Marker::Live,
                    stopped: marker == Marker::Stopped,
                    ..state
                },
                cx,
            )
        });
        retitle(&thread, marker, cx);
        sync_panels(&thread, marker, cx);
    }
}

/// Rewrite the persisted thread title so the sidebar shows the marker.
fn retitle(thread: &str, marker: Marker, cx: &mut App) {
    let Some(store) = TerminalThreadMetadataStore::try_global(cx) else {
        return;
    };
    let Some(mut metadata) = store
        .read(cx)
        .entries()
        .find(|metadata| metadata.terminal_id.to_key_string() == thread)
        .cloned()
    else {
        return;
    };
    metadata.title = with_marker(&metadata.title, marker).into();
    metadata.custom_title = metadata
        .custom_title
        .map(|title| with_marker(&title, marker).into());
    store.update(cx, |store, cx| store.save(metadata, cx));
}

fn sync_panels(thread: &str, marker: Marker, cx: &mut App) {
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
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            continue;
        };
        panel.update(cx, |panel, cx| {
            panel.set_terminal_marker(thread, marker, cx)
        });
    }
}

#[cfg(test)]
mod tests {
    //! Every test uses a temp dir for the jobs dir (never the real
    //! `~/.claude`) and canned `claude agents --json` text (never the real CLI).
    use super::*;
    use crate::terminal_attention::{AttachThreads, TerminalAttention};
    use gpui::TestAppContext;
    use std::path::PathBuf;

    const LIVE: &str =
        r#"[{"id":"aaaa1111","sessionId":"aaaa1111-0000","name":"live","state":"done"}]"#;
    const EMPTY: &str = "[]";

    fn job(dir: &Path, id: &str, state: &str) {
        let path = dir.join(id);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("state.json"), format!(r#"{{"state":"{state}"}}"#)).unwrap();
    }

    #[test]
    fn classify_live_dead_stopped_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Some(dir.path());
        job(dir.path(), "aaaa1111", "done");
        job(dir.path(), "dead9999", "done");
        job(dir.path(), "5e0b5555", "stopped");
        job(dir.path(), "fa117777", "failed");
        // live: in the list.
        assert_eq!(classify(Some(LIVE), jobs, "aaaa1111"), Class::Live);
        // dead: gone from the list, job dir still there.
        assert_eq!(classify(Some(LIVE), jobs, "dead9999"), Class::Dead);
        assert_eq!(classify(Some(LIVE), jobs, "fa117777"), Class::Dead);
        // stopped: explicit state, or the job dir was removed.
        assert_eq!(classify(Some(LIVE), jobs, "5e0b5555"), Class::Stopped);
        assert_eq!(classify(Some(LIVE), jobs, "feed0000"), Class::Stopped);
        // unknown: no/garbage CLI output, unreadable state.json, no jobs dir.
        assert_eq!(classify(None, jobs, "aaaa1111"), Class::Unknown);
        assert_eq!(classify(Some("not json"), jobs, "aaaa1111"), Class::Unknown);
        assert_eq!(classify(Some("{}"), jobs, "aaaa1111"), Class::Unknown);
        std::fs::write(dir.path().join("dead9999/state.json"), "{{garbage").unwrap();
        assert_eq!(classify(Some(LIVE), jobs, "dead9999"), Class::Unknown);
        std::fs::remove_file(dir.path().join("dead9999/state.json")).unwrap();
        assert_eq!(classify(Some(LIVE), jobs, "dead9999"), Class::Unknown);
        let missing = dir.path().join("no-such-jobs-dir");
        assert_eq!(
            classify(Some(LIVE), Some(&missing), "dead9999"),
            Class::Unknown
        );
        // A live row whose state.json says stopped/failed is not live.
        job(dir.path(), "aaaa1111", "stopped");
        assert_eq!(classify(Some(LIVE), jobs, "aaaa1111"), Class::Stopped);
    }

    #[test]
    fn debounce_marks_on_the_second_poll_and_clears_at_once() {
        let mut tracker = Tracker::default();
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live), None);
        assert_eq!(
            tracker.observe("t", Class::Dead, Marker::Live),
            Some(Marker::Stale)
        );
        // Already marked: nothing more to do.
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Stale), None);
        // Live again: cleared on the first poll.
        assert_eq!(
            tracker.observe("t", Class::Live, Marker::Stale),
            Some(Marker::Live)
        );
        // One dead poll between two live ones never marks (respawn gap).
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live), None);
        assert_eq!(tracker.observe("t", Class::Live, Marker::Live), None);
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live), None);
        // Dead then stopped restarts the count; stopped gets its own marker.
        assert_eq!(tracker.observe("t", Class::Stopped, Marker::Live), None);
        assert_eq!(
            tracker.observe("t", Class::Stopped, Marker::Live),
            Some(Marker::Stopped)
        );
    }

    #[test]
    fn unknown_never_changes_state_or_the_count() {
        let mut tracker = Tracker::default();
        for marker in [Marker::Live, Marker::Stale, Marker::Stopped] {
            for _ in 0..5 {
                assert_eq!(tracker.observe("t", Class::Unknown, marker), None);
            }
        }
        // An unknown poll between two dead polls neither resets nor advances.
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live), None);
        assert_eq!(tracker.observe("t", Class::Unknown, Marker::Live), None);
        assert_eq!(
            tracker.observe("t", Class::Dead, Marker::Live),
            Some(Marker::Stale)
        );
    }

    #[test]
    fn titles_carry_exactly_one_marker() {
        assert_eq!(with_marker("Mgr", Marker::Stale), "[stale] Mgr");
        assert_eq!(with_marker("[stale] Mgr", Marker::Stale), "[stale] Mgr");
        assert_eq!(with_marker("[stale] Mgr", Marker::Stopped), "[stopped] Mgr");
        assert_eq!(with_marker("[stopped] Mgr", Marker::Live), "Mgr");
        assert_eq!(strip_marker("Mgr"), "Mgr");
    }

    fn metadata(
        id: crate::agent_panel::TerminalId,
        title: &str,
    ) -> crate::terminal_thread_metadata_store::TerminalThreadMetadata {
        crate::terminal_thread_metadata_store::TerminalThreadMetadata {
            terminal_id: id,
            title: title.to_string().into(),
            custom_title: None,
            created_at: chrono::Utc::now(),
            worktree_paths: Default::default(),
            remote_connection: None,
            working_directory: Some(PathBuf::from("/tmp")),
        }
    }

    /// End to end through `poll_threads`: a live -> dead -> live session flips
    /// the persisted stale flag and the title within two polls, no click; a
    /// stopped session gets its own marker; an unknown poll changes nothing.
    #[gpui::test]
    async fn polls_mark_clear_and_ignore_unknown(cx: &mut TestAppContext) {
        let db = db::kvp::KeyValueStore::open_test_db("terminal_lifecycle_poll").await;
        let (restore, titles, attention) = cx.update(|cx| {
            TerminalThreadMetadataStore::init_global(cx);
            (
                TerminalRestoreStore::init_with_db(db, cx),
                TerminalThreadMetadataStore::global(cx),
                TerminalAttention::init(cx),
            )
        });
        let dir = tempfile::tempdir().unwrap();
        let (live_id, stop_id) = (
            crate::agent_panel::TerminalId::test_new(),
            crate::agent_panel::TerminalId::test_new(),
        );
        job(dir.path(), "aaaa1111", "done");
        job(dir.path(), "5e0b5555", "stopped");
        cx.update(|cx| {
            for (id, command, title) in [
                (live_id, "claude attach aaaa1111", "Live"),
                (stop_id, "claude attach 5e0b5555", "Stop"),
            ] {
                restore.update(cx, |store, cx| {
                    store.set(
                        &id.to_key_string(),
                        TerminalRestoreState {
                            init_command: Some(command.into()),
                            open: true,
                            ..Default::default()
                        },
                        cx,
                    )
                });
                titles.update(cx, |store, cx| store.save(metadata(id, title), cx));
            }
        });
        let threads = || {
            let local: BTreeMap<String, String> = [
                (live_id.to_key_string(), "aaaa1111".to_string()),
                (stop_id.to_key_string(), "5e0b5555".to_string()),
            ]
            .into();
            AttachThreads {
                typed: local.clone(),
                local,
                ..Default::default()
            }
        };
        let base_cx = cx.to_async();
        let poll = |json: Option<&'static str>| {
            let attention = attention.clone();
            let jobs = dir.path().to_path_buf();
            let threads = threads();
            let mut async_cx = base_cx.clone();
            async move {
                crate::terminal_attention::poll_threads(
                    &attention,
                    threads,
                    Vec::new(),
                    Some(jobs),
                    move || json.map(str::to_string),
                    &mut async_cx,
                )
                .await
            }
        };
        let shown = |cx: &mut TestAppContext, id: crate::agent_panel::TerminalId| {
            let state = restore.read_with(cx, |s, _| s.state(&id.to_key_string()));
            let title = titles.read_with(cx, |s, _| s.entry(id).unwrap().title.to_string());
            (state.stale, state.stopped, title)
        };

        // Live session, stopped session (state.json) not in the list.
        poll(Some(LIVE)).await;
        assert_eq!(shown(cx, live_id), (false, false, "Live".into()));
        assert_eq!(
            shown(cx, stop_id),
            (false, false, "Stop".into()),
            "debounce"
        );
        poll(Some(LIVE)).await;
        assert_eq!(shown(cx, stop_id), (true, true, "[stopped] Stop".into()));
        // Unknown polls change nothing.
        poll(None).await;
        poll(Some("garbage")).await;
        assert_eq!(shown(cx, live_id), (false, false, "Live".into()));
        assert_eq!(shown(cx, stop_id), (true, true, "[stopped] Stop".into()));
        // live -> dead: marked on the second poll, persisted.
        poll(Some(EMPTY)).await;
        assert_eq!(shown(cx, live_id), (false, false, "Live".into()));
        poll(Some(EMPTY)).await;
        assert_eq!(shown(cx, live_id), (true, false, "[stale] Live".into()));
        // dead -> live: cleared on the next poll, title restored.
        poll(Some(LIVE)).await;
        assert_eq!(shown(cx, live_id), (false, false, "Live".into()));
        let command = restore.read_with(cx, |s, _| s.state(&live_id.to_key_string()).init_command);
        assert_eq!(command.as_deref(), Some("claude attach aaaa1111"));
    }
}
