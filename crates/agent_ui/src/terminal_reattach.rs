//! CPZed: in-place auto-reattach of `claude attach` terminal threads (L2).
//!
//! When the session behind a thread is live again (respawned: same 8-hex id,
//! design U1) the saved `init_command` is typed into the thread's EXISTING
//! PTY, so title / section / parent / order stay and no new thread appears.
//!
//! Eligibility (all must hold): the session class is live; the PTY foreground
//! is the shell (never type into a busy terminal); and one of (a) the thread
//! was stale and is live now, (d) the session's `startedAt` is newer than the
//! last time this thread was seen attached, (m) a manual detach of a still-live
//! session with `thread.on_manual_detach = reattach`, after
//! `thread.manual_detach_reattach_after_s`, or (r) the sidebar "Reattach" item.
//! A plain manual detach is left alone by default. A stopped or dead session is
//! never reattached (design U4: attach would wake it, a silent restart).
//!
//! Tries are single-flight per thread (one write per poll, then
//! `thread.reattach_backoff_s`), at most `thread.reattach_max_tries` per live
//! period; then the thread stays detached. `dry_run` writes nothing.
//!
//! A saved id that is gone is followed through
//! `jobs/<old>/state.json.sessionId` to the live row with that sessionId
//! (design 6.3); the thread's stored command is rewritten to the new id first.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{App, Global};

use crate::agent_panel::{AgentPanel, ForegroundProbe, TerminalId};
use crate::lifecycle_config::{OnManualDetach, Settings};
use crate::terminal_attention::{attach_running, find_session_id};
use crate::terminal_lifecycle::Class;
use crate::terminal_restore;
use crate::terminal_restore_store::{TerminalRestoreState, TerminalRestoreStore};

/// What the thread's PTY has in the foreground.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Foreground {
    /// No process (display-only terminal, or the child exited).
    NoProcess,
    /// The process table could not be read this time.
    Unreadable,
    Argv(Vec<String>),
}

impl Foreground {
    /// Runs the probe (blocking: call off the UI thread).
    pub fn of(probe: ForegroundProbe) -> Self {
        match probe {
            None => Self::NoProcess,
            Some(probe) => probe().map_or(Self::Unreadable, Self::Argv),
        }
    }

    /// Whether the thread's own attach is the foreground. `None`: unknown.
    pub fn running(&self, target: &str) -> Option<bool> {
        match self {
            Self::NoProcess => Some(false),
            Self::Unreadable => None,
            Self::Argv(argv) => Some(attach_running(target, argv)),
        }
    }

    /// Whether an interactive shell is the foreground (nothing running in it).
    pub fn is_shell(&self) -> bool {
        let Self::Argv(argv) = self else {
            return false;
        };
        let Some(program) = argv.first() else {
            return false;
        };
        let name = program.rsplit('/').next().unwrap_or(program);
        let name = name.trim_start_matches('-');
        matches!(
            name,
            "zsh" | "bash" | "sh" | "fish" | "dash" | "ksh" | "tcsh" | "csh" | "nu" | "elvish"
        ) && argv.len() == 1
    }
}

/// What the agents list says about a thread's session this poll.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fact {
    /// The row's `startedAt` (ms since the epoch).
    pub started_at_ms: Option<u64>,
    /// The saved id is gone but the same sessionId is live under this id.
    pub moved_to: Option<String>,
}

/// `startedAt` (ms) of the live row `target` names.
pub fn started_at_ms(agents_json: &str, target: &str) -> Option<u64> {
    let agents: serde_json::Value = serde_json::from_str(agents_json).ok()?;
    let id = find_session_id(agents_json, target)?;
    let row = agents
        .as_array()?
        .iter()
        .find(|row| row.get("id").and_then(|v| v.as_str()) == Some(&id))?;
    let value = row.get("startedAt")?;
    value.as_u64().or_else(|| value.as_f64().map(|n| n as u64))
}

/// Design 6.3: the saved id `target` is not live, but `jobs/<target>/state.json`
/// names a sessionId that a live row carries under another id.
pub fn resolve_moved(agents_json: &str, jobs_dir: &Path, target: &str) -> Option<String> {
    if !target.bytes().all(|b| b.is_ascii_hexdigit()) || target.len() < 6 {
        return None;
    }
    let agents: serde_json::Value = serde_json::from_str(agents_json).ok()?;
    let rows = agents.as_array()?;
    if find_session_id(agents_json, target).is_some() {
        return None; // still live under its own id
    }
    let session_id = crate::job_state::JobState::read(jobs_dir, target)?.session_id?;
    rows.iter().find_map(|row| {
        let same = row.get("sessionId").and_then(|v| v.as_str()) == Some(session_id.as_str());
        let id = row.get("id")?.as_str()?;
        (same && id != target).then(|| id.to_string())
    })
}

/// Facts per local thread; a thread whose id moved is classified live (its
/// session is running), so L1 does not mark it stale. Blocking reads.
pub fn gather(
    agents_json: Option<&str>,
    jobs_dir: Option<&Path>,
    targets: &BTreeMap<String, String>,
    classes: &mut BTreeMap<String, Class>,
) -> BTreeMap<String, Fact> {
    let mut facts = BTreeMap::new();
    let Some(json) = agents_json else {
        return facts;
    };
    for (thread, target) in targets {
        let moved_to = jobs_dir.and_then(|dir| resolve_moved(json, dir, target));
        let started = match &moved_to {
            Some(new_id) => started_at_ms(json, new_id),
            None => started_at_ms(json, target),
        };
        if moved_to.is_some() {
            classes.insert(thread.clone(), Class::Live);
        }
        if moved_to.is_some() || started.is_some() {
            facts.insert(
                thread.clone(),
                Fact {
                    started_at_ms: started,
                    moved_to,
                },
            );
        }
    }
    facts
}

/// One poll's observation of a thread.
#[derive(Debug, Clone)]
pub struct Obs {
    pub class: Class,
    pub foreground: Foreground,
    /// Our own attach is the foreground (`None`: unknown).
    pub attached: Option<bool>,
    /// Was stale and is live now (L1 just cleared the mark).
    pub revived: bool,
    pub started_at_ms: Option<u64>,
}

#[derive(Debug, Default)]
struct Entry {
    /// Last time the thread was seen attached (or a reattach was typed).
    last_attach_ms: Option<u64>,
    /// Since when the foreground has been the shell after an attach.
    detached_since_ms: Option<u64>,
    /// A reattach is wanted (until the attach is seen running).
    pending: bool,
    manual: bool,
    tries: u32,
    next_at_ms: u64,
}

/// Per-thread reattach state (pure; time is injected).
#[derive(Debug, Default)]
pub struct Reattacher {
    threads: BTreeMap<String, Entry>,
}

impl Global for Reattacher {}

impl Reattacher {
    /// The sidebar's "Reattach": the next poll tries again from scratch,
    /// through the same gates.
    pub fn request(&mut self, thread: &str) {
        let entry = self.threads.entry(thread.to_string()).or_default();
        entry.manual = true;
        entry.tries = 0;
        entry.next_at_ms = 0;
    }

    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.threads.retain(|thread, _| keep(thread));
    }

    /// Feed one poll; `true` = type the saved command into the PTY now.
    pub fn observe(&mut self, thread: &str, obs: &Obs, settings: &Settings, now_ms: u64) -> bool {
        let entry = self.threads.entry(thread.to_string()).or_default();
        match obs.class {
            Class::Unknown => return false, // never changes state
            Class::Dead | Class::Stopped => {
                // A new live period starts when the session is live again.
                *entry = Entry {
                    last_attach_ms: entry.last_attach_ms,
                    ..Entry::default()
                };
                return false;
            }
            Class::Live => {}
        }
        if obs.attached == Some(true) {
            entry.last_attach_ms = Some(now_ms);
            entry.detached_since_ms = None;
            entry.pending = false;
            entry.manual = false;
            // A successful attach ends the try series: the next respawn gets
            // a fresh budget (max_tries only bounds failed attempts in a row).
            entry.tries = 0;
            entry.next_at_ms = 0;
            return false;
        }
        let shell = obs.foreground.is_shell();
        if shell && entry.last_attach_ms.is_some() && entry.detached_since_ms.is_none() {
            entry.detached_since_ms = Some(now_ms);
        }
        if settings.dry_run {
            entry.pending = false;
            entry.manual = false;
            return false;
        }
        let respawned = matches!(
            (obs.started_at_ms, entry.last_attach_ms),
            (Some(started), Some(last)) if started > last
        );
        let manual_detach = settings.on_manual_detach == OnManualDetach::Reattach
            && entry.detached_since_ms.is_some_and(|since| {
                now_ms.saturating_sub(since)
                    >= settings.manual_detach_reattach_after.as_millis() as u64
            });
        if obs.revived || respawned || manual_detach || entry.manual {
            entry.pending = true;
        }
        if !entry.pending || !shell {
            return false; // busy or unreadable foreground: never type into it
        }
        if entry.tries >= settings.reattach_max_tries {
            entry.pending = false;
            entry.manual = false;
            return false; // leave it detached
        }
        if now_ms < entry.next_at_ms {
            return false;
        }
        entry.tries += 1;
        let wait = settings
            .reattach_backoff
            .get(entry.tries as usize - 1)
            .or(settings.reattach_backoff.last())
            .copied()
            .unwrap_or_default();
        entry.next_at_ms = now_ms + wait.as_millis() as u64;
        entry.manual = false;
        true
    }

    /// Record that the command was typed (it counts as an attach for `startedAt`).
    pub fn typed(&mut self, thread: &str, now_ms: u64) {
        let entry = self.threads.entry(thread.to_string()).or_default();
        entry.last_attach_ms = Some(entry.last_attach_ms.unwrap_or(0).max(now_ms));
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Whether a saved command can be reattached from here (a local attach).
pub fn can_reattach(thread: &str, cx: &App) -> bool {
    TerminalRestoreStore::try_global(cx)
        .and_then(|store| store.read(cx).state(thread).init_command)
        .is_some_and(|command| terminal_restore::attach_target(&command).is_some())
}

/// The sidebar "Reattach" item: the next poll retries through the same gates.
pub fn request_reattach(thread: &str, cx: &mut App) {
    cx.default_global::<Reattacher>().request(thread);
}

/// Rewrite `command`'s attach target `old` to `new`.
fn rewrite_target(command: &str, old: &str, new: &str) -> Option<String> {
    (terminal_restore::attach_target(command)? == old).then(|| command.replacen(old, new, 1))
}

/// Everything one poll knows about the local threads.
pub struct Poll<'a> {
    pub classes: &'a BTreeMap<String, Class>,
    pub facts: &'a BTreeMap<String, Fact>,
    pub foreground: &'a BTreeMap<String, Foreground>,
    pub targets: &'a BTreeMap<String, String>,
    /// Threads L1 just cleared from stale (not stopped).
    pub revived: &'a [String],
}

/// Apply one poll: follow moved ids, then reattach what is eligible.
pub fn apply(poll: &Poll, cx: &mut App) {
    let settings = crate::lifecycle_config::settings(cx);
    if !settings.enabled {
        return;
    }
    let Some(restore) = TerminalRestoreStore::try_global(cx) else {
        return;
    };
    let now = now_ms();
    let mut writes = Vec::new();
    for (thread, class) in poll.classes {
        let Some(target) = poll.targets.get(thread) else {
            continue;
        };
        let fact = poll.facts.get(thread).cloned().unwrap_or_default();
        let foreground = poll
            .foreground
            .get(thread)
            .cloned()
            .unwrap_or(Foreground::Unreadable);
        let obs = Obs {
            class: *class,
            attached: foreground.running(target),
            foreground,
            revived: poll.revived.contains(thread),
            started_at_ms: fact.started_at_ms,
        };
        // Nothing to type: skip before a try is counted.
        if restore
            .read(cx)
            .state(thread)
            .init_command
            .is_none_or(|command| command.trim().is_empty())
        {
            continue;
        }
        let wants_write = cx
            .default_global::<Reattacher>()
            .observe(thread, &obs, &settings, now);
        if !wants_write {
            continue;
        }
        let state = restore.read(cx).state(thread);
        let Some(mut command) = state.init_command.clone() else {
            continue;
        };
        if let Some(new_id) = &fact.moved_to
            && let Some(rewritten) = rewrite_target(&command, target, new_id)
        {
            command = rewritten;
        }
        writes.push((thread.clone(), state, command));
    }
    cx.default_global::<Reattacher>()
        .retain(|thread| poll.classes.contains_key(thread));
    for (thread, state, command) in writes {
        if !type_into_panels(&thread, &command, cx) {
            continue; // the thread is not open in any panel
        }
        cx.default_global::<Reattacher>().typed(&thread, now);
        if state.init_command.as_deref() != Some(command.as_str()) {
            restore.update(cx, |store, cx| {
                store.set(
                    &thread,
                    TerminalRestoreState {
                        init_command: Some(command),
                        ..state
                    },
                    cx,
                )
            });
        }
    }
}

/// Test seam: when installed, "typing" is recorded here instead of reaching a PTY.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TypedLog(pub Vec<(String, String)>);

#[cfg(test)]
impl Global for TypedLog {}

/// Type `command` + Enter into the open thread's PTY. `false`: not open.
fn type_into_panels(thread: &str, command: &str, cx: &mut App) -> bool {
    #[cfg(test)]
    if cx.has_global::<TypedLog>() {
        cx.global_mut::<TypedLog>()
            .0
            .push((thread.to_string(), command.to_string()));
        return true;
    }
    let Ok(id) = TerminalId::from_key_string(thread) else {
        return false;
    };
    let Some(state) = workspace::AppState::try_global(cx) else {
        return false;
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
        if panel.update(cx, |panel, cx| panel.reattach_terminal(id, command, cx)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    //! Pure state-machine tests; the end-to-end ones run `poll_threads` over a
    //! temp jobs dir and a temp HOME config (never the real `~/.claude`).
    use super::*;
    use std::time::Duration;

    const S: u64 = 1000;

    fn shell() -> Foreground {
        Foreground::Argv(vec!["-zsh".into()])
    }

    fn attach() -> Foreground {
        Foreground::Argv(vec!["claude".into(), "attach".into(), "aaaa1111".into()])
    }

    fn obs(class: Class, foreground: Foreground) -> Obs {
        let attached = foreground.running("aaaa1111");
        Obs {
            class,
            foreground,
            attached,
            revived: false,
            started_at_ms: None,
        }
    }

    #[test]
    fn shell_detection_is_conservative() {
        assert!(shell().is_shell());
        assert!(Foreground::Argv(vec!["/bin/bash".into()]).is_shell());
        assert!(!attach().is_shell());
        assert!(!Foreground::Argv(vec!["vim".into(), "x".into()]).is_shell());
        assert!(!Foreground::Argv(vec!["zsh".into(), "-c".into(), "sleep 9".into()]).is_shell());
        assert!(!Foreground::Unreadable.is_shell());
        assert!(!Foreground::NoProcess.is_shell());
    }

    #[test]
    fn stale_then_live_reattaches_once() {
        let settings = Settings::default();
        let mut state = Reattacher::default();
        // attached, then the session dies (attach exits), then respawns.
        assert!(!state.observe("t", &obs(Class::Live, attach()), &settings, S));
        assert!(!state.observe("t", &obs(Class::Dead, shell()), &settings, 2 * S));
        let mut live = obs(Class::Live, shell());
        live.revived = true;
        assert!(state.observe("t", &live, &settings, 3 * S));
        // Same poll again, nothing typed twice inside the backoff.
        live.revived = false;
        assert!(!state.observe("t", &live, &settings, 4 * S));
        // The attach shows up: done.
        assert!(!state.observe("t", &obs(Class::Live, attach()), &settings, 9 * S));
        assert!(!state.observe("t", &obs(Class::Live, shell()), &settings, 10 * S));
    }

    #[test]
    fn busy_foreground_never_gets_a_write_but_keeps_the_wish() {
        let settings = Settings::default();
        let mut state = Reattacher::default();
        let mut busy = obs(Class::Live, Foreground::Argv(vec!["vim".into()]));
        busy.revived = true;
        assert!(!state.observe("t", &busy, &settings, S));
        assert!(!state.observe(
            "t",
            &obs(Class::Live, Foreground::Unreadable),
            &settings,
            2 * S
        ));
        assert!(!state.observe(
            "t",
            &obs(Class::Live, Foreground::NoProcess),
            &settings,
            3 * S
        ));
        // The terminal comes back to the shell: the latched wish fires.
        assert!(state.observe("t", &obs(Class::Live, shell()), &settings, 4 * S));
    }

    #[test]
    fn stopped_dead_and_unknown_never_write() {
        let settings = Settings::default();
        for class in [Class::Stopped, Class::Dead, Class::Unknown] {
            let mut state = Reattacher::default();
            let mut o = obs(class, shell());
            o.revived = true;
            o.started_at_ms = Some(99 * S);
            assert!(!state.observe("t", &o, &settings, S), "{class:?}");
        }
        // A pending wish dies with the live period.
        let mut state = Reattacher::default();
        let mut busy = obs(Class::Live, Foreground::Argv(vec!["vim".into()]));
        busy.revived = true;
        state.observe("t", &busy, &settings, S);
        state.observe("t", &obs(Class::Stopped, shell()), &settings, 2 * S);
        assert!(!state.observe("t", &obs(Class::Live, shell()), &settings, 3 * S));
    }

    #[test]
    fn manual_detach_leaves_by_default_and_reattaches_when_configured() {
        let leave = Settings::default();
        let mut state = Reattacher::default();
        state.observe("t", &obs(Class::Live, attach()), &leave, S);
        for n in 2..200 {
            assert!(!state.observe("t", &obs(Class::Live, shell()), &leave, n * S));
        }
        // Non-default: reattach after 30 s (default), here 12 s.
        let settings = Settings {
            on_manual_detach: OnManualDetach::Reattach,
            manual_detach_reattach_after: Duration::from_secs(12),
            ..Settings::default()
        };
        let mut state = Reattacher::default();
        state.observe("t", &obs(Class::Live, attach()), &settings, S);
        assert!(!state.observe("t", &obs(Class::Live, shell()), &settings, 2 * S));
        assert!(!state.observe("t", &obs(Class::Live, shell()), &settings, 13 * S));
        assert!(state.observe("t", &obs(Class::Live, shell()), &settings, 14 * S));
    }

    #[test]
    fn newer_started_at_than_the_last_attach_reattaches() {
        let settings = Settings::default();
        let mut state = Reattacher::default();
        let mut o = obs(Class::Live, attach());
        o.started_at_ms = Some(500);
        state.observe("t", &o, &settings, 10 * S);
        // Same start time, detached by hand: left alone.
        let mut o = obs(Class::Live, shell());
        o.started_at_ms = Some(500);
        assert!(!state.observe("t", &o, &settings, 11 * S));
        // Respawned after the last attach: reattached.
        o.started_at_ms = Some(10 * S + 1);
        assert!(state.observe("t", &o, &settings, 12 * S));
        // A thread never seen attached has no baseline.
        let mut fresh = Reattacher::default();
        assert!(!fresh.observe("n", &o, &settings, 12 * S));
    }

    #[test]
    fn backoff_and_max_tries_per_live_period() {
        let settings = Settings::default(); // 5 / 30 / 120 s, 3 tries
        let mut state = Reattacher::default();
        let mut live = obs(Class::Live, shell());
        live.revived = true;
        assert!(state.observe("t", &live, &settings, 100 * S)); // try 1
        live.revived = false;
        assert!(!state.observe("t", &live, &settings, 104 * S)); // inside 5 s
        assert!(state.observe("t", &live, &settings, 105 * S)); // try 2
        assert!(!state.observe("t", &live, &settings, 134 * S)); // inside 30 s
        assert!(state.observe("t", &live, &settings, 135 * S)); // try 3
        assert!(!state.observe("t", &live, &settings, 254 * S)); // inside 120 s
        assert!(!state.observe("t", &live, &settings, 255 * S)); // max tries: give up
        assert!(!state.observe("t", &live, &settings, 999 * S));
        // A new live period (dead, then live again) starts over.
        state.observe("t", &obs(Class::Dead, shell()), &settings, 1000 * S);
        live.revived = true;
        assert!(state.observe("t", &live, &settings, 1001 * S));
        // Non-default: 2 tries with a flat 1 s backoff.
        let settings = Settings {
            reattach_max_tries: 2,
            reattach_backoff: vec![Duration::from_secs(1)],
            ..Settings::default()
        };
        let mut state = Reattacher::default();
        live.revived = true;
        assert!(state.observe("t", &live, &settings, S));
        live.revived = false;
        assert!(state.observe("t", &live, &settings, 2 * S));
        assert!(!state.observe("t", &live, &settings, 4 * S));
    }

    /// More successful respawns in a row than `reattach_max_tries`: each
    /// attach seen running resets the budget, so none is left detached.
    #[test]
    fn successful_respawns_do_not_use_up_the_tries() {
        let settings = Settings::default(); // 3 tries
        let mut state = Reattacher::default();
        let mut now = 100 * S;
        state.observe("t", &obs(Class::Live, attach()), &settings, now);
        for round in 0..6 {
            // The session respawns (newer startedAt), the attach exited.
            now += 10 * S;
            let mut shell_obs = obs(Class::Live, shell());
            shell_obs.started_at_ms = Some(now);
            assert!(
                state.observe("t", &shell_obs, &settings, now),
                "round {round}"
            );
            // The attach comes up.
            now += 6 * S;
            assert!(!state.observe("t", &obs(Class::Live, attach()), &settings, now));
        }
    }

    #[test]
    fn dry_run_writes_nothing() {
        let settings = Settings {
            dry_run: true,
            ..Settings::default()
        };
        let mut state = Reattacher::default();
        let mut live = obs(Class::Live, shell());
        live.revived = true;
        assert!(!state.observe("t", &live, &settings, S));
        live.revived = false;
        assert!(!state.observe("t", &live, &settings, 99 * S));
    }

    #[test]
    fn manual_request_goes_through_the_same_gates() {
        let settings = Settings::default();
        let mut state = Reattacher::default();
        state.request("t");
        let busy = obs(Class::Live, Foreground::Argv(vec!["vim".into()]));
        assert!(!state.observe("t", &busy, &settings, S));
        assert!(state.observe("t", &obs(Class::Live, shell()), &settings, 2 * S));
        state.request("t");
        assert!(!state.observe("t", &obs(Class::Dead, shell()), &settings, 3 * S));
        assert!(!state.observe("t", &obs(Class::Stopped, shell()), &settings, 4 * S));
    }

    fn job(dir: &Path, id: &str, session_id: &str) {
        let path = dir.join(id);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("state.json"),
            format!(r#"{{"state":"done","sessionId":"{session_id}"}}"#),
        )
        .unwrap();
    }

    #[test]
    fn id_resolution_follows_the_session_id() {
        let dir = tempfile::tempdir().unwrap();
        job(dir.path(), "01d01d01", "sess-1");
        let json = r#"[{"id":"2e2e2e2e","sessionId":"sess-1","name":"x","state":"done","startedAt":1234}]"#;
        assert_eq!(
            resolve_moved(json, dir.path(), "01d01d01").as_deref(),
            Some("2e2e2e2e")
        );
        // Still live under its own id: nothing to resolve.
        let same = r#"[{"id":"01d01d01","sessionId":"sess-1","state":"done"}]"#;
        assert_eq!(resolve_moved(same, dir.path(), "01d01d01"), None);
        // No job dir, a different session, garbage: nothing.
        assert_eq!(resolve_moved(json, dir.path(), "99999999"), None);
        job(dir.path(), "01d01d02", "other");
        assert_eq!(resolve_moved(json, dir.path(), "01d01d02"), None);
        assert_eq!(resolve_moved("garbage", dir.path(), "01d01d01"), None);
        assert_eq!(started_at_ms(json, "2e2e2e2e"), Some(1234));
        // A moved thread is classified live and carries the new start time.
        let mut classes = BTreeMap::from([("t".to_string(), Class::Dead)]);
        let targets = BTreeMap::from([("t".to_string(), "01d01d01".to_string())]);
        let facts = gather(Some(json), Some(dir.path()), &targets, &mut classes);
        assert_eq!(classes["t"], Class::Live);
        assert_eq!(facts["t"].moved_to.as_deref(), Some("2e2e2e2e"));
        assert_eq!(facts["t"].started_at_ms, Some(1234));
        assert_eq!(
            rewrite_target("claude attach 01d01d01", "01d01d01", "2e2e2e2e").as_deref(),
            Some("claude attach 2e2e2e2e")
        );
        assert_eq!(rewrite_target("claude attach other", "01d01d01", "x"), None);
    }

    use crate::agent_panel::TerminalId;
    use crate::terminal_attention::{AttachThreads, TerminalAttention};
    use crate::terminal_thread_metadata_store::{
        TerminalThreadMetadata, TerminalThreadMetadataStore,
    };
    use gpui::TestAppContext;

    const OLD: &str = r#"[{"id":"aaaa1111","sessionId":"aaaa1111-0000","name":"x","state":"done","startedAt":1000}]"#;
    const EMPTY: &str = "[]";

    struct Rig {
        restore: gpui::Entity<TerminalRestoreStore>,
        titles: gpui::Entity<TerminalThreadMetadataStore>,
        attention: gpui::Entity<TerminalAttention>,
        home: tempfile::TempDir,
        jobs: tempfile::TempDir,
        id: TerminalId,
    }

    impl Rig {
        async fn new(
            cx: &mut TestAppContext,
            name: &'static str,
            config: &str,
            command: &str,
        ) -> Self {
            let db = db::kvp::KeyValueStore::open_test_db(name).await;
            let home = tempfile::tempdir().unwrap();
            let jobs = tempfile::tempdir().unwrap();
            let id = TerminalId::test_new();
            let rig = cx.update(|cx| {
                TerminalThreadMetadataStore::init_global(cx);
                cx.set_global(TypedLog::default());
                let path = crate::lifecycle_config::config_path(home.path());
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, config).unwrap();
                crate::lifecycle_config::install_for_test(home.path(), cx);
                let restore = TerminalRestoreStore::init_with_db(db, cx);
                let titles = TerminalThreadMetadataStore::global(cx);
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
                titles.update(cx, |store, cx| {
                    store.save(
                        TerminalThreadMetadata {
                            terminal_id: id,
                            title: "Thread".into(),
                            custom_title: None,
                            created_at: chrono::Utc::now(),
                            worktree_paths: Default::default(),
                            remote_connection: None,
                            working_directory: None,
                        },
                        cx,
                    )
                });
                (restore, titles, TerminalAttention::init(cx))
            });
            Self {
                restore: rig.0,
                titles: rig.1,
                attention: rig.2,
                home,
                jobs,
                id,
            }
        }

        fn set_config(&self, cx: &mut TestAppContext, text: &str) {
            std::fs::write(crate::lifecycle_config::config_path(self.home.path()), text).unwrap();
            cx.update(crate::lifecycle_config::reload_for_test);
        }

        fn job(&self, id: &str, state: &str, session_id: &str) {
            let path = self.jobs.path().join(id);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(
                path.join("state.json"),
                format!(r#"{{"state":"{state}","sessionId":"{session_id}"}}"#),
            )
            .unwrap();
        }

        /// One poll with the thread's foreground argv.
        async fn poll(&self, cx: &mut TestAppContext, json: &'static str, argv: &[&str]) {
            let key = self.id.to_key_string();
            let command = self
                .restore
                .read_with(cx, |s, _| s.state(&key).init_command);
            let target = command
                .as_deref()
                .and_then(terminal_restore::attach_target)
                .unwrap()
                .to_string();
            self.poll_with_target(cx, json, argv, &target).await;
        }

        /// A poll for an explicit attach target (the saved command may be blank).
        async fn poll_with_target(
            &self,
            cx: &mut TestAppContext,
            json: &'static str,
            argv: &[&str],
            target: &str,
        ) {
            let key = self.id.to_key_string();
            let local = BTreeMap::from([(key.clone(), target.to_string())]);
            let threads = AttachThreads {
                typed: local.clone(),
                local,
                ..Default::default()
            };
            let argv: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
            let probe: ForegroundProbe = Some(Box::new(move || Some(argv)));
            let mut async_cx = cx.to_async();
            crate::terminal_attention::poll_threads(
                &self.attention,
                threads,
                vec![(key, probe)],
                Some(self.jobs.path().to_path_buf()),
                move || Some(json.to_string()),
                &mut async_cx,
            )
            .await;
        }

        fn typed(&self, cx: &mut TestAppContext) -> Vec<String> {
            cx.update(|cx| {
                cx.global::<TypedLog>()
                    .0
                    .iter()
                    .map(|(_, command)| command.clone())
                    .collect()
            })
        }

        fn state(&self, cx: &mut TestAppContext) -> TerminalRestoreState {
            let key = self.id.to_key_string();
            self.restore.read_with(cx, |s, _| s.state(&key))
        }

        fn thread_count(&self, cx: &mut TestAppContext) -> usize {
            self.titles.read_with(cx, |s, _| s.entries().count())
        }
    }

    const SHELL: &[&str] = &["-zsh"];
    const ATTACHED: &[&str] = &["claude", "attach", "aaaa1111"];
    const ATTACH: &str = "claude attach aaaa1111";

    /// stale -> live reattaches once, in place: no new thread, title, command
    /// and open flag kept, stale cleared; a second poll inside the backoff
    /// types nothing; the attach showing up ends it. Temp HOME + jobs dir.
    #[gpui::test]
    async fn stale_to_live_reattaches_once_in_place(cx: &mut TestAppContext) {
        let rig = Rig::new(cx, "reattach_stale_live", "{}", ATTACH).await;
        rig.job("aaaa1111", "done", "aaaa1111-0000");
        rig.poll(cx, OLD, ATTACHED).await;
        // The session dies; the attach exits to the shell: stale after 2 polls.
        rig.poll(cx, EMPTY, SHELL).await;
        rig.poll(cx, EMPTY, SHELL).await;
        assert!(rig.state(cx).stale);
        assert!(
            rig.typed(cx).is_empty(),
            "a dead session is never typed into"
        );
        // Respawned under the same id: reattached by the very next poll.
        rig.poll(cx, OLD, SHELL).await;
        assert_eq!(rig.typed(cx), vec![ATTACH.to_string()]);
        let state = rig.state(cx);
        assert!(!state.stale && state.open);
        assert_eq!(state.init_command.as_deref(), Some(ATTACH));
        assert_eq!(rig.thread_count(cx), 1);
        rig.titles.read_with(cx, |s, _| {
            assert_eq!(s.entry(rig.id).unwrap().title.as_ref(), "Thread")
        });
        // Inside the 5 s backoff: nothing more; then the attach is up.
        rig.poll(cx, OLD, SHELL).await;
        rig.poll(cx, OLD, ATTACHED).await;
        rig.poll(cx, OLD, ATTACHED).await;
        assert_eq!(rig.typed(cx).len(), 1);
    }

    #[gpui::test]
    async fn busy_foreground_gets_no_write(cx: &mut TestAppContext) {
        let rig = Rig::new(cx, "reattach_busy", "{}", ATTACH).await;
        rig.job("aaaa1111", "done", "aaaa1111-0000");
        rig.poll(cx, OLD, ATTACHED).await;
        rig.poll(cx, EMPTY, SHELL).await;
        rig.poll(cx, EMPTY, SHELL).await;
        assert!(rig.state(cx).stale);
        // Live again, but the user is in vim: never typed into.
        rig.poll(cx, OLD, &["vim", "notes.txt"]).await;
        rig.poll(cx, OLD, &["vim", "notes.txt"]).await;
        assert!(rig.typed(cx).is_empty());
        // Back at the prompt: the pending reattach goes through.
        rig.poll(cx, OLD, SHELL).await;
        assert_eq!(rig.typed(cx).len(), 1);
    }

    #[gpui::test]
    async fn stopped_and_dead_sessions_are_never_typed_into(cx: &mut TestAppContext) {
        // on_stopped = marker keeps the thread so the test can look at it.
        let rig = Rig::new(
            cx,
            "reattach_stopped",
            r#"{"thread":{"on_stopped":"marker"}}"#,
            ATTACH,
        )
        .await;
        rig.job("aaaa1111", "stopped", "aaaa1111-0000");
        rig.poll(cx, OLD, ATTACHED).await;
        for _ in 0..4 {
            rig.poll(cx, EMPTY, SHELL).await;
        }
        assert!(rig.state(cx).stopped);
        // Not in the list, job says stopped; and a plain dead one.
        assert!(rig.typed(cx).is_empty());
        rig.job("aaaa1111", "failed", "aaaa1111-0000");
        for _ in 0..4 {
            rig.poll(cx, EMPTY, SHELL).await;
        }
        assert!(rig.typed(cx).is_empty());
    }

    /// Non-default `thread.on_manual_detach = reattach` (after 0 s): a detach of
    /// a live session is retyped; the default `leave` types nothing.
    #[gpui::test]
    async fn manual_detach_leave_versus_reattach(cx: &mut TestAppContext) {
        let rig = Rig::new(cx, "reattach_detach", "{}", ATTACH).await;
        rig.job("aaaa1111", "done", "aaaa1111-0000");
        rig.poll(cx, OLD, ATTACHED).await;
        for _ in 0..3 {
            rig.poll(cx, OLD, SHELL).await;
        }
        assert!(rig.typed(cx).is_empty(), "default leaves a manual detach");
        rig.set_config(
            cx,
            r#"{"thread":{"on_manual_detach":"reattach","manual_detach_reattach_after_s":0}}"#,
        );
        rig.poll(cx, OLD, SHELL).await;
        assert_eq!(rig.typed(cx), vec![ATTACH.to_string()]);
    }

    /// Non-default `reattach_backoff_s = [0]` and `reattach_max_tries = 2`: two
    /// writes, then the thread is left detached.
    #[gpui::test]
    async fn backoff_and_max_tries_follow_the_config(cx: &mut TestAppContext) {
        let config = r#"{"thread":{"reattach_backoff_s":[0],"reattach_max_tries":2}}"#;
        let rig = Rig::new(cx, "reattach_tries", config, ATTACH).await;
        rig.job("aaaa1111", "done", "aaaa1111-0000");
        rig.poll(cx, OLD, ATTACHED).await;
        rig.poll(cx, EMPTY, SHELL).await;
        rig.poll(cx, EMPTY, SHELL).await;
        for _ in 0..5 {
            rig.poll(cx, OLD, SHELL).await;
        }
        assert_eq!(rig.typed(cx).len(), 2);
    }

    /// The saved id is gone but its sessionId is live under a new id: the
    /// stored command is rewritten, then typed.
    #[gpui::test]
    async fn moved_id_is_resolved_and_the_command_rewritten(cx: &mut TestAppContext) {
        const MOVED: &str = r#"[{"id":"2e2e2e2e","sessionId":"5e55a1d0-1111","name":"x","state":"done","startedAt":4000000000000}]"#;
        let rig = Rig::new(cx, "reattach_moved", "{}", ATTACH).await;
        rig.job("aaaa1111", "done", "5e55a1d0-1111");
        rig.poll(cx, OLD, ATTACHED).await;
        rig.poll(cx, MOVED, SHELL).await;
        assert_eq!(rig.typed(cx), vec!["claude attach 2e2e2e2e".to_string()]);
        assert_eq!(
            rig.state(cx).init_command.as_deref(),
            Some("claude attach 2e2e2e2e")
        );
        assert!(!rig.state(cx).stale);
    }

    #[gpui::test]
    async fn dry_run_and_disabled_write_nothing(cx: &mut TestAppContext) {
        let rig = Rig::new(cx, "reattach_dry", r#"{"dry_run":true}"#, ATTACH).await;
        rig.job("aaaa1111", "done", "aaaa1111-0000");
        rig.poll(cx, OLD, ATTACHED).await;
        rig.poll(cx, EMPTY, SHELL).await;
        rig.poll(cx, EMPTY, SHELL).await;
        assert!(rig.state(cx).stale, "dry_run still marks");
        rig.poll(cx, OLD, SHELL).await;
        rig.poll(cx, OLD, SHELL).await;
        assert!(!rig.state(cx).stale);
        assert!(rig.typed(cx).is_empty());
        rig.set_config(cx, r#"{"enabled":false}"#);
        rig.poll(cx, OLD, SHELL).await;
        assert!(rig.typed(cx).is_empty());
    }

    /// A blank saved command is never typed and costs no try.
    #[gpui::test]
    async fn blank_saved_command_is_skipped(cx: &mut TestAppContext) {
        let rig = Rig::new(cx, "reattach_blank", "{}", ATTACH).await;
        rig.job("aaaa1111", "done", "aaaa1111-0000");
        rig.poll(cx, OLD, ATTACHED).await;
        rig.poll(cx, EMPTY, SHELL).await;
        rig.poll(cx, EMPTY, SHELL).await;
        assert!(rig.state(cx).stale);
        let key = rig.id.to_key_string();
        cx.update(|cx| {
            rig.restore.update(cx, |store, cx| {
                let state = store.state(&key);
                store.set(
                    &key,
                    TerminalRestoreState {
                        init_command: Some("  ".into()),
                        ..state
                    },
                    cx,
                )
            })
        });
        // Live again with a blank command: nothing typed (the thread has no
        // attach target any more, so it is not even polled).
        rig.poll_with_target(cx, OLD, SHELL, "aaaa1111").await;
        assert!(rig.typed(cx).is_empty());
    }
}
