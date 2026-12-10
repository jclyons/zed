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
use std::time::{Duration, Instant};

use gpui::{App, Entity};

use crate::agent_panel::AgentPanel;
use crate::terminal_restore_store::{TerminalRestoreState, TerminalRestoreStore};
use crate::terminal_thread_metadata_store::TerminalThreadMetadataStore;

/// Polls in a row that must report the same gone-class before it is marked
/// (default of `thread.stale_debounce_polls`).
pub const DEBOUNCE_POLLS: u8 = 2;

pub const STALE_PREFIX: &str = "[stale] ";
pub const STOPPED_PREFIX: &str = "[stopped] ";

/// What one poll says about a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// In `claude agents --json` (and not stopped/failed in its state.json).
    Live,
    /// Deliberately stopped: state.json `stopped`, its job dir was removed, or
    /// a valid stop record (`stop_record`) exists for it.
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
        // A stop record the row has outlived (respawned or attach-revived
        // after the stop: `startedAt` newer than `stopped_at`) is cleared now,
        // so a later death of the revived session classifies Dead, not Stopped.
        if let Some(stopped) = jobs_dir.and_then(crate::stop_record::dir_for_jobs)
            && let Some(id) = id.as_deref()
        {
            crate::stop_record::clear_if_void(&stopped, id, json);
        }
        return match id.and_then(|id| job_state(&id)).flatten().as_deref() {
            Some("stopped") => Class::Stopped,
            Some("failed") => Class::Dead,
            _ => Class::Live,
        };
    }
    // Not in the list: a valid stop record (W1, written by `--agent-stop`
    // before `claude stop`) says it was stopped deliberately. A listed row is
    // live above whatever the record says (respawned or revived since).
    // Records are keyed by the exact 8-hex job id: a name or short-prefix
    // attach target never matches one and keeps today's classification.
    if let Some(stopped) = jobs_dir.and_then(crate::stop_record::dir_for_jobs)
        && crate::stop_record::valid(&stopped, target, Some(json)).is_some()
    {
        return Class::Stopped;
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

/// Whether `agents_json` can vouch that a session is gone: it was fetched and
/// lists at least one session. A restarting daemon fails or lists none.
pub fn is_usable_agents_list(agents_json: Option<&str>) -> bool {
    agents_json
        .and_then(|json| {
            serde_json::from_str::<Vec<serde_json::Map<String, serde_json::Value>>>(json).ok()
        })
        .is_some_and(|rows| !rows.is_empty())
}

/// Per-thread debounce of gone-classes.
#[derive(Default)]
pub struct Tracker {
    pending: BTreeMap<String, (Class, u8)>,
    /// Since when each thread has continuously carried a stale/stopped mark
    /// while the agents list was usable (in memory only: a restart starts over, which only delays a close).
    marked_since: BTreeMap<String, Instant>,
}

impl Tracker {
    /// Feed one poll's class for a thread currently showing `current`;
    /// returns the marker to switch to, if any.
    pub fn observe(
        &mut self,
        thread: &str,
        class: Class,
        current: Marker,
        debounce: u32,
    ) -> Option<Marker> {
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
        (u32::from(count) >= debounce && current != wanted).then_some(wanted)
    }

    /// Forget threads that are no longer polled.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.pending.retain(|thread, _| keep(thread));
        self.marked_since.retain(|thread, _| keep(thread));
    }

    /// Records what `thread` shows after one poll. A gone class starts or
    /// continues the clock of a mark, a live one (or no mark) resets it, and
    /// `Unknown` leaves it as it was.
    fn track_mark(&mut self, thread: &str, class: Class, shown: Marker, now: Instant) {
        if shown == Marker::Live || class == Class::Live {
            self.marked_since.remove(thread);
        } else if class != Class::Unknown {
            self.marked_since.entry(thread.to_string()).or_insert(now);
        }
    }

    /// Starts every mark's age over, leaving the marks themselves alone: time
    /// spent without a usable agents list does not count toward a close.
    pub fn restart_mark_ages(&mut self) {
        self.marked_since.clear();
    }

    /// How long `thread` has continuously been marked stale or stopped.
    pub fn marked_for(&self, thread: &str, now: Instant) -> Option<Duration> {
        self.marked_since
            .get(thread)
            .map(|since| now.saturating_duration_since(*since))
    }
}

/// Apply one poll's classes: marks/clears through `TerminalRestoreStore::set`,
/// rewrites the thread's title prefix, and syncs an open panel's flag.
pub fn apply(
    tracker: &Entity<crate::terminal_attention::TerminalAttention>,
    classes: &BTreeMap<String, Class>,
    cx: &mut App,
) -> Vec<String> {
    // CPZed LC: `enabled` is the master switch (nothing is marked or cleared);
    // `dry_run` keeps marking on but suppresses reattach (L2) and the close of
    // a stopped thread (`on_stopped = close`, otherwise it marks like `marker`).
    // Returns the threads that went from stale (not stopped) to live now.
    let settings = crate::lifecycle_config::settings(cx);
    if !settings.enabled {
        // Nothing is being checked, so no mark counts as continuously held.
        tracker.update(cx, |attention, _| {
            attention.lifecycle_mut().retain(|_| false)
        });
        return Vec::new();
    }
    let Some(restore) = TerminalRestoreStore::try_global(cx) else {
        return Vec::new();
    };
    let states: BTreeMap<String, TerminalRestoreState> = classes
        .keys()
        .map(|thread| (thread.clone(), restore.read(cx).state(thread)))
        .collect();
    let mut changes = Vec::new();
    let now = cx.background_executor().now();
    tracker.update(cx, |attention, _| {
        let tracker = attention.lifecycle_mut();
        tracker.retain(|thread| classes.contains_key(thread));
        for (thread, class) in classes {
            let state = states[thread].clone();
            let current = Marker::of(&state);
            let change = tracker.observe(thread, *class, current, settings.stale_debounce_polls);
            tracker.track_mark(thread, *class, change.unwrap_or(current), now);
            if let Some(marker) = change {
                changes.push((thread.clone(), state, marker));
            }
        }
    });
    let mut revived = Vec::new();
    for (thread, state, marker) in changes {
        if marker == Marker::Live && state.stale && !state.stopped {
            revived.push(thread.clone());
        }
        let close = marker == Marker::Stopped
            && settings.on_stopped == crate::lifecycle_config::OnStopped::Close
            && !settings.dry_run;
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
        if close {
            close_thread(&thread, cx);
            continue;
        }
        retitle(&thread, marker, cx);
        sync_panels(&thread, marker, cx);
    }
    revived
}

/// `thread.on_stopped = close`: close the thread of a deliberately stopped
/// session (the standing close-on-end rule), through its owning window like
/// the sidebar close, and drop its metadata row (idempotent; also covers a
/// thread of a closed workspace, as `--agent-close` does).
fn close_thread(thread: &str, cx: &mut App) {
    let Ok(id) = crate::agent_panel::TerminalId::from_key_string(thread) else {
        return;
    };
    if let Some(state) = workspace::AppState::try_global(cx) {
        let targets: Vec<_> = state
            .workspace_store
            .read(cx)
            .workspaces_with_windows()
            .map(|(window, workspace)| (window, workspace.clone()))
            .collect();
        for (window, workspace) in targets {
            let Some(panel) = workspace
                .upgrade()
                .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
            else {
                continue;
            };
            if !panel.read(cx).has_terminal(id) {
                continue;
            }
            window
                .update(cx, |_, window, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.close_stopped_terminal(id, window, cx);
                    })
                })
                .ok();
        }
    }
    if let Some(store) = TerminalThreadMetadataStore::try_global(cx) {
        store.update(cx, |store, cx| store.delete(id, cx));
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
    const D: u32 = DEBOUNCE_POLLS as u32;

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

    /// W1: a stop record turns "not listed" into Stopped; a listed row stays
    /// live (respawned after the record); garbage or no record stays Dead.
    /// Temp HOME (`<tmp>/.claude/jobs`), never the real `~/.claude`.
    #[test]
    fn classify_honours_stop_records() {
        let home = tempfile::tempdir().unwrap();
        let jobs_dir = home.path().join(".claude").join("jobs");
        let jobs = Some(jobs_dir.as_path());
        let stopped = crate::stop_record::dir(home.path());
        job(&jobs_dir, "aaaa1111", "done");
        job(&jobs_dir, "dead9999", "done");
        // No record: dead as today.
        assert_eq!(classify(Some(EMPTY), jobs, "dead9999"), Class::Dead);
        // Record + not listed: stopped.
        let record = crate::stop_record::StopRecord {
            id: "dead9999".into(),
            session_id: None,
            name: Some("w".into()),
            stopped_at: 1_000,
            by: Some(crate::stop_record::BY_AGENT_STOP.into()),
        };
        crate::stop_record::write(&stopped, &record).unwrap();
        assert_eq!(classify(Some(EMPTY), jobs, "dead9999"), Class::Stopped);
        // Unknown CLI output still wins over the record.
        assert_eq!(classify(None, jobs, "dead9999"), Class::Unknown);
        // Respawned after the record (newer startedAt, listed): live.
        let respawned =
            r#"[{"id":"dead9999","sessionId":"s","name":"w","state":"done","startedAt":2000}]"#;
        assert_eq!(classify(Some(respawned), jobs, "dead9999"), Class::Live);
        // Listed with an older startedAt (stop still in flight): live too.
        let older =
            r#"[{"id":"dead9999","sessionId":"s","name":"w","state":"done","startedAt":500}]"#;
        assert_eq!(classify(Some(older), jobs, "dead9999"), Class::Live);
        // Garbage record: treated as absent, so dead.
        std::fs::write(stopped.join("dead9999.json"), "{{garbage").unwrap();
        assert_eq!(classify(Some(EMPTY), jobs, "dead9999"), Class::Dead);
        // A record without a job dir still says stopped (record beats removal).
        crate::stop_record::write(
            &stopped,
            &crate::stop_record::StopRecord {
                id: "feed0000".into(),
                ..record
            },
        )
        .unwrap();
        assert_eq!(classify(Some(EMPTY), jobs, "feed0000"), Class::Stopped);
        // Revived after the stop (listed, newer startedAt) clears the record,
        // so dying on its own later is Dead, not Stopped.
        crate::stop_record::write(
            &stopped,
            &crate::stop_record::StopRecord {
                id: "dead9999".into(),
                session_id: None,
                name: None,
                stopped_at: 1_000,
                by: None,
            },
        )
        .unwrap();
        assert_eq!(classify(Some(EMPTY), jobs, "dead9999"), Class::Stopped);
        assert_eq!(classify(Some(respawned), jobs, "dead9999"), Class::Live);
        assert_eq!(crate::stop_record::read(&stopped, "dead9999"), None);
        assert_eq!(classify(Some(EMPTY), jobs, "dead9999"), Class::Dead);
        // A listed row older than the record (stop in flight) keeps it.
        crate::stop_record::write(
            &stopped,
            &crate::stop_record::StopRecord::new("dead9999", None, None, "t"),
        )
        .unwrap();
        assert_eq!(classify(Some(older), jobs, "dead9999"), Class::Live);
        assert_eq!(classify(Some(EMPTY), jobs, "dead9999"), Class::Stopped);
        // A name target never matches a record (keyed by the 8-hex id).
        assert_eq!(classify(Some(EMPTY), jobs, "w"), Class::Dead);
        // A live session with no record is untouched.
        assert_eq!(classify(Some(LIVE), jobs, "aaaa1111"), Class::Live);
    }

    #[test]
    fn debounce_marks_on_the_second_poll_and_clears_at_once() {
        let mut tracker = Tracker::default();
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live, D), None);
        assert_eq!(
            tracker.observe("t", Class::Dead, Marker::Live, D),
            Some(Marker::Stale)
        );
        // Already marked: nothing more to do.
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Stale, D), None);
        // Live again: cleared on the first poll.
        assert_eq!(
            tracker.observe("t", Class::Live, Marker::Stale, D),
            Some(Marker::Live)
        );
        // One dead poll between two live ones never marks (respawn gap).
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live, D), None);
        assert_eq!(tracker.observe("t", Class::Live, Marker::Live, D), None);
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live, D), None);
        // Dead then stopped restarts the count; stopped gets its own marker.
        assert_eq!(tracker.observe("t", Class::Stopped, Marker::Live, D), None);
        assert_eq!(
            tracker.observe("t", Class::Stopped, Marker::Live, D),
            Some(Marker::Stopped)
        );
    }

    /// Non-default `thread.stale_debounce_polls`: 1 marks at once, 3 waits for
    /// the third poll, and a different class in between restarts the count.
    #[test]
    fn debounce_follows_the_configured_poll_count() {
        let mut tracker = Tracker::default();
        assert_eq!(
            tracker.observe("t", Class::Dead, Marker::Live, 1),
            Some(Marker::Stale)
        );
        let mut tracker = Tracker::default();
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live, 3), None);
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live, 3), None);
        assert_eq!(
            tracker.observe("t", Class::Dead, Marker::Live, 3),
            Some(Marker::Stale)
        );
    }

    #[test]
    fn unknown_never_changes_state_or_the_count() {
        let mut tracker = Tracker::default();
        for marker in [Marker::Live, Marker::Stale, Marker::Stopped] {
            for _ in 0..5 {
                assert_eq!(tracker.observe("t", Class::Unknown, marker, D), None);
            }
        }
        // An unknown poll between two dead polls neither resets nor advances.
        assert_eq!(tracker.observe("t", Class::Dead, Marker::Live, D), None);
        assert_eq!(tracker.observe("t", Class::Unknown, Marker::Live, D), None);
        assert_eq!(
            tracker.observe("t", Class::Dead, Marker::Live, D),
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
        // `on_stopped = marker` keeps the stopped thread to look at (the
        // default, `close`, is tested below). Temp HOME only.
        let home = tempfile::tempdir().unwrap();
        let config = crate::lifecycle_config::config_path(home.path());
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, r#"{"thread":{"on_stopped":"marker"}}"#).unwrap();
        let (restore, titles, attention) = cx.update(|cx| {
            crate::lifecycle_config::install_for_test(home.path(), cx);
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

    /// L1 reads LC's loader at NON-default values, end to end through
    /// `poll_threads`: `stale_debounce_polls = 3` delays the mark to the third
    /// poll, `enabled = false` stops marking and clearing altogether, and
    /// `dry_run = true` does not suppress marking. Temp HOME only.
    #[gpui::test]
    async fn polls_follow_the_loaded_config(cx: &mut TestAppContext) {
        let db = db::kvp::KeyValueStore::open_test_db("terminal_lifecycle_config").await;
        let home = tempfile::tempdir().unwrap();
        let write_config = |text: &str| {
            let path = crate::lifecycle_config::config_path(home.path());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write_config(r#"{"thread":{"stale_debounce_polls":3},"dry_run":true}"#);
        let (restore, attention) = cx.update(|cx| {
            TerminalThreadMetadataStore::init_global(cx);
            crate::lifecycle_config::install_for_test(home.path(), cx);
            (
                TerminalRestoreStore::init_with_db(db, cx),
                TerminalAttention::init(cx),
            )
        });
        let settings = cx.update(|cx| crate::lifecycle_config::settings(cx));
        assert_eq!(settings.stale_debounce_polls, 3);
        assert!(settings.dry_run);
        let jobs = tempfile::tempdir().unwrap();
        job(jobs.path(), "aaaa1111", "done");
        let id = crate::agent_panel::TerminalId::test_new();
        cx.update(|cx| {
            restore.update(cx, |store, cx| {
                store.set(
                    &id.to_key_string(),
                    TerminalRestoreState {
                        init_command: Some("claude attach aaaa1111".into()),
                        open: true,
                        ..Default::default()
                    },
                    cx,
                )
            });
        });
        let base_cx = cx.to_async();
        let poll = |json: &'static str| {
            let attention = attention.clone();
            let jobs = jobs.path().to_path_buf();
            let local: BTreeMap<String, String> =
                [(id.to_key_string(), "aaaa1111".to_string())].into();
            let threads = AttachThreads {
                typed: local.clone(),
                local,
                ..Default::default()
            };
            let mut async_cx = base_cx.clone();
            async move {
                crate::terminal_attention::poll_threads(
                    &attention,
                    threads,
                    Vec::new(),
                    Some(jobs),
                    move || Some(json.to_string()),
                    &mut async_cx,
                )
                .await
            }
        };
        let stale = |cx: &mut TestAppContext| {
            restore.read_with(cx, |store, _| store.state(&id.to_key_string()).stale)
        };
        // Three dead polls are needed (the default would mark on the second).
        poll(EMPTY).await;
        poll(EMPTY).await;
        assert!(!stale(cx));
        poll(EMPTY).await;
        assert!(stale(cx));
        // enabled = false: the stale mark is neither cleared nor set.
        write_config(r#"{"enabled":false}"#);
        cx.update(crate::lifecycle_config::reload_for_test);
        poll(LIVE).await;
        assert!(
            stale(cx),
            "disabled: a live session does not clear the mark"
        );
        // Enabled again (back to defaults): live clears at once.
        write_config("{}");
        cx.update(crate::lifecycle_config::reload_for_test);
        poll(LIVE).await;
        assert!(!stale(cx));
    }

    /// `thread.on_stopped`: the default `close` removes the thread of a stopped
    /// session (its metadata row) once the debounce passes, leaving `marker`
    /// and `dry_run` to keep it with the `[stopped]` marker. Temp HOME only.
    async fn check_on_stopped(
        cx: &mut TestAppContext,
        name: &'static str,
        config: &str,
        closed: bool,
    ) {
        {
            let db = db::kvp::KeyValueStore::open_test_db(name).await;
            let home = tempfile::tempdir().unwrap();
            let path = crate::lifecycle_config::config_path(home.path());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, config).unwrap();
            let jobs = tempfile::tempdir().unwrap();
            job(jobs.path(), "5e0b5555", "stopped");
            let id = crate::agent_panel::TerminalId::test_new();
            let (restore, titles, attention) = cx.update(|cx| {
                crate::lifecycle_config::install_for_test(home.path(), cx);
                TerminalThreadMetadataStore::init_global(cx);
                let restore = TerminalRestoreStore::init_with_db(db, cx);
                let titles = TerminalThreadMetadataStore::global(cx);
                restore.update(cx, |store, cx| {
                    store.set(
                        &id.to_key_string(),
                        TerminalRestoreState {
                            init_command: Some("claude attach 5e0b5555".into()),
                            open: true,
                            ..Default::default()
                        },
                        cx,
                    )
                });
                titles.update(cx, |store, cx| store.save(metadata(id, "Stop"), cx));
                (restore, titles, TerminalAttention::init(cx))
            });
            let mut async_cx = cx.to_async();
            for _ in 0..3 {
                let local: BTreeMap<String, String> =
                    [(id.to_key_string(), "5e0b5555".to_string())].into();
                let threads = AttachThreads {
                    typed: local.clone(),
                    local,
                    ..Default::default()
                };
                crate::terminal_attention::poll_threads(
                    &attention,
                    threads,
                    Vec::new(),
                    Some(jobs.path().to_path_buf()),
                    || Some(EMPTY.to_string()),
                    &mut async_cx,
                )
                .await;
            }
            let present = titles.read_with(cx, |store, _| store.entry(id).is_some());
            assert_eq!(!present, closed, "{name}");
            let state = restore.read_with(cx, |store, _| store.state(&id.to_key_string()));
            if name == "close_disabled" {
                assert!(!state.stale, "{name}: disabled marks nothing");
            } else {
                assert!(state.stopped, "{name}");
            }
            if !closed && name != "close_disabled" {
                let title =
                    titles.read_with(cx, |store, _| store.entry(id).unwrap().title.to_string());
                assert_eq!(title, "[stopped] Stop", "{name}");
            }
        }
    }

    // One test per case: the metadata test db is shared by name inside a test.
    #[gpui::test]
    async fn stopped_thread_closes_by_default(cx: &mut TestAppContext) {
        check_on_stopped(cx, "close_default", "{}", true).await;
    }

    #[gpui::test]
    async fn stopped_thread_stays_with_on_stopped_marker(cx: &mut TestAppContext) {
        let config = r#"{"thread":{"on_stopped":"marker"}}"#;
        check_on_stopped(cx, "close_marker", config, false).await;
    }

    #[gpui::test]
    async fn stopped_thread_stays_in_dry_run(cx: &mut TestAppContext) {
        check_on_stopped(cx, "close_dry_run", r#"{"dry_run":true}"#, false).await;
    }

    #[gpui::test]
    async fn stopped_thread_untouched_when_disabled(cx: &mut TestAppContext) {
        check_on_stopped(cx, "close_disabled", r#"{"enabled":false}"#, false).await;
    }
    /// W1 end to end: a session that left the list with a stop record (its
    /// state.json still says `done`, as after a real `claude stop`) is closed by
    /// the default `on_stopped = close`; without a record it is only marked
    /// stale, as today. Temp HOME (`<tmp>/.claude/...`) only.
    async fn check_stop_record_close(cx: &mut TestAppContext, name: &'static str, record: bool) {
        let db = db::kvp::KeyValueStore::open_test_db(name).await;
        let home = tempfile::tempdir().unwrap();
        let jobs_dir = home.path().join(".claude").join("jobs");
        job(&jobs_dir, "dead9999", "done");
        if record {
            crate::stop_record::write(
                &crate::stop_record::dir(home.path()),
                &crate::stop_record::StopRecord::new(
                    "dead9999",
                    None,
                    None,
                    crate::stop_record::BY_AGENT_STOP,
                ),
            )
            .unwrap();
        }
        let id = crate::agent_panel::TerminalId::test_new();
        let (restore, titles, attention) = cx.update(|cx| {
            crate::lifecycle_config::install_for_test(home.path(), cx);
            TerminalThreadMetadataStore::init_global(cx);
            let restore = TerminalRestoreStore::init_with_db(db, cx);
            let titles = TerminalThreadMetadataStore::global(cx);
            restore.update(cx, |store, cx| {
                store.set(
                    &id.to_key_string(),
                    TerminalRestoreState {
                        init_command: Some("claude attach dead9999".into()),
                        open: true,
                        ..Default::default()
                    },
                    cx,
                )
            });
            titles.update(cx, |store, cx| store.save(metadata(id, "W"), cx));
            (restore, titles, TerminalAttention::init(cx))
        });
        let mut async_cx = cx.to_async();
        for _ in 0..3 {
            let local: BTreeMap<String, String> =
                [(id.to_key_string(), "dead9999".to_string())].into();
            let threads = AttachThreads {
                typed: local.clone(),
                local,
                ..Default::default()
            };
            crate::terminal_attention::poll_threads(
                &attention,
                threads,
                Vec::new(),
                Some(jobs_dir.clone()),
                || Some(EMPTY.to_string()),
                &mut async_cx,
            )
            .await;
        }
        let present = titles.read_with(cx, |store, _| store.entry(id).is_some());
        let state = restore.read_with(cx, |store, _| store.state(&id.to_key_string()));
        assert!(state.stale, "{name}");
        if record {
            assert!(!present, "{name}: closed");
            assert!(state.stopped, "{name}");
        } else {
            assert!(present, "{name}: kept");
            assert!(!state.stopped, "{name}: dead, not stopped");
            let title = titles.read_with(cx, |store, _| store.entry(id).unwrap().title.to_string());
            assert_eq!(title, "[stale] W", "{name}");
        }
    }

    #[gpui::test]
    async fn stop_record_closes_the_thread(cx: &mut TestAppContext) {
        check_stop_record_close(cx, "stop_record_close", true).await;
    }

    #[gpui::test]
    async fn no_stop_record_stays_dead(cx: &mut TestAppContext) {
        check_stop_record_close(cx, "stop_record_absent", false).await;
    }
}
